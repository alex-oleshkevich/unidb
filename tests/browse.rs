mod common;

use common::{all, server};
use unidb::browse::{Field, Page, PageSql, Unbalanced, next_order, sorted};
use unidb::catalog::{Catalog, Fill, ObjectKind, Table, TableColumn};
use unidb::completion::quoted;
use unidb::db::{Access, Engine, Password, Session, Target};

const ROWS: usize = 1_200;

fn table(key: &[(&str, u32)]) -> Table {
    Table {
        schema: "public".into(),
        name: "Orders".into(),
        kind: ObjectKind::Table,
        estimated_rows: None,
        has_rowid: true,
        has_hidden_columns: false,
        columns: ["id", "line", "total"]
            .iter()
            .map(|name| TableColumn {
                name: name.to_string(),
                type_name: "bigint".into(),
                nullable: false,
                is_invisible: false,
                fill: Fill::Anyone,
                has_order: true,
                key_place: key
                    .iter()
                    .find(|(column, _)| column == name)
                    .map(|(_, place)| *place),
                values: Vec::new(),
            })
            .collect(),
    }
}

fn page(filter: &str, order: &str) -> Page {
    Page {
        filter: filter.into(),
        order: order.into(),
        ..Page::default()
    }
}

fn sql(table: &Table, engine: Engine, page: &Page) -> String {
    PageSql::new(table, engine, page).unwrap().text
}

// A page follows the key of its table, after the order the user asks for.
// GIVEN a table with the key (line, id)
// WHEN the third page is read without an order, and the first with an order that ends descending
// THEN the third page follows the key and skips two pages
// AND the ordered page ends with the key in the same direction
#[test]
fn orders_a_page_by_the_key() {
    let table = table(&[("line", 1), ("id", 2)]);
    let third = Page {
        number: 2,
        ..Page::default()
    };

    assert_eq!(
        sql(&table, Engine::Postgres, &third),
        "select *, line, id from public.\"Orders\"\norder by line, id\nlimit 501 offset 1000"
    );
    assert_eq!(
        sql(&table, Engine::Postgres, &page("total > 1", "total desc")),
        "select *, line, id from public.\"Orders\"\nwhere (total > 1\n)\n\
         order by total desc\n, line desc, id desc\nlimit 501 offset 0"
    );
}

// Text that leaves its place in the statement never reaches the server.
// GIVEN filters that close the bracket, add a statement, or leave a quote or a comment open
// WHEN the page is built
// THEN each is refused, in WHERE and in ORDER BY
// AND so is a comment whose text MySQL or MariaDB runs
// AND brackets, quotes and semicolons that are part of a condition pass
#[test]
fn refuses_text_that_leaves_the_field() {
    let table = table(&[]);
    for text in [
        "1 = 1) or (1 = 1",
        "1 = 1); drop table orders; --",
        "1 = 1; select 1",
        "total in (1, 2",
        "total = 1)",
        "note = 'open",
        "1 = 1 /* open",
    ] {
        for engine in [Engine::Postgres, Engine::MySql, Engine::Sqlite] {
            assert_eq!(
                PageSql::new(&table, engine, &page(text, "")),
                Err(Unbalanced(Field::Filter)),
                "{text}"
            );
            assert_eq!(
                PageSql::new(&table, engine, &page("", text)),
                Err(Unbalanced(Field::Order)),
                "{text}"
            );
        }
    }

    for text in ["1 /*! ) or (1 */", "1 /*M!100100 ) or (1 */"] {
        assert_eq!(
            PageSql::new(&table, Engine::MySql, &page(text, "")),
            Err(Unbalanced(Field::Filter)),
            "{text}"
        );
    }

    for text in ["note = ');'", "(a or b) and c", "a -- ) ;", "a /* ( */"] {
        assert!(PageSql::new(&table, Engine::Postgres, &page(text, "")).is_ok());
    }
}

// An error is shown at the place the user typed.
// GIVEN a page with a filter and an order
// WHEN the server points at a word of the filter, a word of the order, and the table name
// THEN the first two are places in their fields and the last one is in neither
#[test]
fn finds_the_field_of_an_error() {
    let built = PageSql::new(
        &table(&[("id", 1)]),
        Engine::Postgres,
        &page("a and state", "x, when"),
    )
    .unwrap();
    let at = |word: &str| built.text.find(word).unwrap();

    assert_eq!(built.field_at(at("state")), Some((Field::Filter, 6)));
    assert_eq!(built.field_at(at("when")), Some((Field::Order, 3)));
    assert_eq!(built.field_at(at("Orders")), None);
}

// A click on a header and the ORDER BY field say the same thing.
// GIVEN a column that needs quotes
// WHEN its header is clicked three times
// THEN the order goes ascending, descending and away
// AND the header shows the direction each time
#[test]
fn a_header_steps_through_the_orders() {
    let engine = Engine::Postgres;

    let first = next_order("total desc", "Placed \"at\"", engine);
    let second = next_order(&first, "Placed \"at\"", engine);
    let third = next_order(&second, "Placed \"at\"", engine);

    assert_eq!(first, "\"Placed \"\"at\"\"\"");
    assert_eq!(sorted(&first, engine), [("Placed \"at\"".into(), false)]);
    assert_eq!(sorted(&second, engine), [("Placed \"at\"".into(), true)]);
    assert_eq!(third, "");
    assert_eq!(
        sorted("lower(name) desc, total desc nulls last", engine),
        [("total".into(), true)]
    );
}

// Every row stands on exactly one page, whatever the order leaves undecided.
// GIVEN 1,200 rows with three grades, in a table with odd names, with and without a key
// WHEN all pages are read, in the order of the grade and without an order
// THEN each row is seen once
async fn pages_hold_every_row_once(target: Target, password: Option<Password>) {
    let engine = target.engine();
    let writer = Session::open(target.clone(), password.clone(), Access::Write)
        .await
        .unwrap();
    let (grade, id) = (quoted("Grade \"x\"", engine), quoted("Id", engine));
    for (name, key) in [("With Key", "primary key"), ("No Key", "")] {
        let name = quoted(name, engine);
        let values: Vec<String> = (0..ROWS).map(|n| format!("({}, {n})", n % 3)).collect();
        for sql in [
            format!("drop table if exists {name}"),
            format!("create table {name} ({grade} int, {id} int {key})"),
            format!("insert into {name} values {}", values.join(", ")),
        ] {
            let seen = all(&writer, &sql).await;
            assert!(seen.is_complete(), "{:?}", seen.end);
        }
    }
    let reader = Session::open(target, password, Access::ReadOnly)
        .await
        .unwrap();
    let catalog = Catalog::load(&reader, engine).await.unwrap();

    let by_grade = format!("{grade} desc");
    for (name, order) in [
        ("With Key", by_grade.as_str()),
        ("With Key", ""),
        ("No Key", &by_grade),
        ("No Key", ""),
    ] {
        let table = catalog
            .tables
            .iter()
            .find(|table| table.name == name && table.schema == catalog.current_schema)
            .unwrap();
        let mut found = Vec::new();
        for number in 0..3 {
            let page = Page {
                filter: format!("{id} >= 0 -- all"),
                order: order.into(),
                number,
                ..Page::default()
            };
            let sql = sql(table, engine, &page);
            assert!(sql.contains("order by"), "{sql}");
            let seen = all(&reader, &sql).await;
            assert!(seen.is_complete(), "{:?}", seen.end);
            let rows = seen.texts();
            assert_eq!(rows.len(), [501, 501, 200][number]);
            found.extend(
                rows.iter()
                    .take(500)
                    .map(|row| row[1].parse::<usize>().unwrap()),
            );
        }
        found.sort_unstable();
        assert_eq!(found, (0..ROWS).collect::<Vec<_>>(), "{name}");
    }

    for name in ["With Key", "No Key"] {
        all(&writer, &format!("drop table {}", quoted(name, engine))).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pages_hold_every_row_once_on_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shop.db");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("create table first (id integer);")
        .unwrap();

    pages_hold_every_row_once(Target::Sqlite(path), None).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn pages_hold_every_row_once_on_postgres() {
    let (target, password) = Target::parse(&server("UNIDB_TEST_POSTGRES")).unwrap();

    pages_hold_every_row_once(target, password).await;
}

// A key can have the name of a function, or carry a column that has no order.
// GIVEN a table whose key "user" includes a json column, and a table without a key in two partitions
// WHEN all pages of both are read
// THEN each row is seen once
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn pages_hold_every_row_once_with_odd_keys() {
    let (target, password) = Target::parse(&server("UNIDB_TEST_POSTGRES")).unwrap();
    let writer = Session::open(target.clone(), password.clone(), Access::Write)
        .await
        .unwrap();
    for sql in [
        "drop schema if exists odd_keys cascade",
        "create schema odd_keys",
        "create table odd_keys.included (\"user\" int, note json, primary key (\"user\") include (note))",
        "insert into odd_keys.included select n, '{}' from generate_series(1199, 0, -1) n",
        "create table odd_keys.parts (id int, grade int) partition by hash (id)",
        "create table odd_keys.part_0 partition of odd_keys.parts for values with (modulus 2, remainder 0)",
        "create table odd_keys.part_1 partition of odd_keys.parts for values with (modulus 2, remainder 1)",
        "insert into odd_keys.parts select n, 1 from generate_series(0, 1199) n",
    ] {
        let seen = all(&writer, sql).await;
        assert!(seen.is_complete(), "{sql}: {:?}", seen.end);
    }
    let reader = Session::open(target, password, Access::ReadOnly)
        .await
        .unwrap();
    let catalog = Catalog::load(&reader, Engine::Postgres).await.unwrap();

    for (name, order, ties) in [
        ("included", "", "order by \"user\"\n"),
        ("parts", "grade", "order by grade\n, tableoid, ctid\n"),
    ] {
        let table = catalog
            .tables
            .iter()
            .find(|table| table.schema == "odd_keys" && table.name == name)
            .unwrap();
        let mut found = Vec::new();
        for number in 0..3 {
            let page = Page {
                number,
                ..page("", order)
            };
            let sql = sql(table, Engine::Postgres, &page);
            assert!(sql.contains(ties), "{sql}");
            let seen = all(&reader, &sql).await;
            assert!(seen.is_complete(), "{:?}", seen.end);
            let rows = seen.texts();
            found.extend(
                rows.iter()
                    .take(500)
                    .map(|row| row[0].parse::<usize>().unwrap()),
            );
        }
        found.sort_unstable();
        assert_eq!(found, (0..ROWS).collect::<Vec<_>>(), "{name}");
    }

    all(&writer, "drop schema odd_keys cascade").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn pages_hold_every_row_once_on_mysql() {
    let (target, password) = Target::parse(&server("UNIDB_TEST_MYSQL")).unwrap();

    pages_hold_every_row_once(target, password).await;
}
