mod common;

use common::{all, open, server};
use unidb::catalog::{Catalog, ObjectKind, Table};
use unidb::db::{Access, Engine, Session, Target};

// The tree and the completion get tables, views, columns and links from a read-only connection.
// GIVEN customers, orders that point at them without naming the column, and a view
// WHEN the catalog is read
// THEN it lists customers and orders as tables and paid as a view
// AND only the tables have a row id
// AND orders.customer_id points at customers.id
// AND orders.id is the primary key and orders.note may be NULL
#[tokio::test(flavor = "multi_thread")]
async fn reads_a_sqlite_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shop.db");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "create table customers (id integer primary key);
             create table orders (id integer primary key, note text,
                                  customer_id integer not null references customers);
             create view paid as select id from orders;",
        )
        .unwrap();
    let session = Session::open(Target::Sqlite(path), None, Access::ReadOnly)
        .await
        .unwrap();

    let catalog = Catalog::load(&session, Engine::Sqlite).await.unwrap();

    let tables: Vec<_> = catalog
        .tables
        .iter()
        .map(|table| (table.name.as_str(), table.kind, table.has_rowid))
        .collect();
    assert_eq!(
        tables,
        [
            ("customers", ObjectKind::Table, true),
            ("orders", ObjectKind::Table, true),
            ("paid", ObjectKind::View, false),
        ]
    );
    let [id, note, customer_id] = &catalog.tables[1].columns[..] else {
        panic!("{:?}", catalog.tables[1]);
    };
    assert!(id.key_place == Some(1) && !id.nullable);
    assert!(note.nullable && !customer_id.nullable);
    let [link] = &catalog.foreign_keys[..] else {
        panic!("{:?}", catalog.foreign_keys);
    };
    assert_eq!(
        (link.table.as_str(), link.column.as_str()),
        ("orders", "customer_id")
    );
    assert_eq!(
        (link.target_table.as_str(), link.target_column.as_str()),
        ("customers", "id")
    );
}

// A page of a table follows its key, so the columns of the key keep the order the key gives them.
// GIVEN a table whose key names its second column first
// WHEN the catalog is read
// THEN the key lists the columns in that order
#[tokio::test(flavor = "multi_thread")]
async fn reads_a_key_in_its_own_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shop.db");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("create table lines (line integer, order_id integer, note text, primary key (order_id, line));")
        .unwrap();
    let session = Session::open(Target::Sqlite(path), None, Access::ReadOnly)
        .await
        .unwrap();

    let catalog = Catalog::load(&session, Engine::Sqlite).await.unwrap();

    assert_eq!(catalog.tables[0].key(), ["order_id", "line"]);
}

// An open tab finds its table again on another server, by the rules of that server for names.
// GIVEN a server with the table users
// WHEN a tab that showed Users looks for its table
// THEN SQLite finds users, where PostgreSQL and MySQL have no such table
// AND no engine finds it in another schema
#[test]
fn finds_a_table_by_the_rules_of_the_engine() {
    let catalog = Catalog {
        tables: vec![Table {
            schema: "main".into(),
            name: "users".into(),
            kind: ObjectKind::Table,
            estimated_rows: None,
            has_rowid: true,
            has_hidden_columns: false,
            columns: Vec::new(),
        }],
        ..Catalog::default()
    };

    for engine in [Engine::Sqlite, Engine::Postgres, Engine::MySql] {
        assert_eq!(
            catalog.table(engine, "main", "Users").is_some(),
            engine == Engine::Sqlite
        );
        assert!(catalog.table(engine, "main", "users").is_some());
        assert!(catalog.table(engine, "other", "users").is_none());
    }
}

// A header offers a sort exactly where the server can sort.
// GIVEN a table with columns of many types, arrays and domains of them, an enum and a range
// WHEN the catalog is read, and the server is asked to order by each column
// THEN the columns marked as having no order are those the server refuses
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn knows_which_columns_postgres_can_sort() {
    let session = open(&server("UNIDB_TEST_POSTGRES"), Access::Write).await;
    let types = [
        "int",
        "numeric(9, 2)",
        "text",
        "varchar(9)",
        "char(3)",
        "name",
        "bool",
        "uuid",
        "date",
        "timestamptz",
        "interval",
        "bytea",
        "jsonb",
        "inet",
        "cidr",
        "macaddr",
        "bit(3)",
        "varbit",
        "money",
        "oid",
        "regclass",
        "tsvector",
        "int4range",
        "int4multirange",
        "int[]",
        "text[]",
        "varchar(9)[]",
        "sortable_mood",
        "sortable_mood[]",
        "sortable_code",
        "json",
        "xml",
        "point",
        "box",
        "path",
        "polygon",
        "circle",
        "line",
        "lseg",
        "json[]",
        "point[]",
        "xid",
        "jsonpath",
        "aclitem",
        "sortable_json",
    ];
    let columns: Vec<String> = types
        .iter()
        .enumerate()
        .map(|(place, type_name)| format!("c{place} {type_name}"))
        .collect();
    let create = format!("create table sortable_types ({})", columns.join(", "));
    for sql in [
        "drop table if exists sortable_types",
        "drop domain if exists sortable_code",
        "drop domain if exists sortable_json",
        "drop type if exists sortable_mood",
        "create type sortable_mood as enum ('calm')",
        "create domain sortable_code as text",
        "create domain sortable_json as json",
        &create,
    ] {
        let seen = all(&session, sql).await;
        assert!(seen.is_complete(), "{sql}: {:?}", seen.end);
    }

    let catalog = Catalog::load(&session, Engine::Postgres).await.unwrap();
    let table = catalog
        .table(Engine::Postgres, "public", "sortable_types")
        .unwrap();

    assert_eq!(table.columns.len(), types.len());
    for column in &table.columns {
        let sql = format!("select 1 from sortable_types order by {}", column.name);
        let can_sort = all(&session, &sql).await.is_complete();
        assert_eq!(column.has_order, can_sort, "{}", column.type_name);
    }
}
