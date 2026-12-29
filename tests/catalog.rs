use unidb::catalog::{Catalog, ObjectKind};
use unidb::db::{Access, Engine, Session, Target};

// The tree and the completion get tables, views, columns and links from a read-only connection.
// GIVEN customers, orders that point at them without naming the column, and a view
// WHEN the catalog is read
// THEN it lists customers and orders as tables and paid as a view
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
        .map(|table| (table.name.as_str(), table.kind))
        .collect();
    assert_eq!(
        tables,
        [
            ("customers", ObjectKind::Table),
            ("orders", ObjectKind::Table),
            ("paid", ObjectKind::View),
        ]
    );
    let [id, note, customer_id] = &catalog.tables[1].columns[..] else {
        panic!("{:?}", catalog.tables[1]);
    };
    assert!(id.primary_key && !id.nullable);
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
