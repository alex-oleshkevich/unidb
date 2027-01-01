mod common;

use common::{all, finish, open, server};
use unidb::browse::{Page, PageSql, identity};
use unidb::catalog::{Catalog, Fill, ForeignKey, ObjectKind, Table, TableColumn};
use unidb::db::{
    Access, Cell, Engine, Limits, MAX_CELL_BYTES, MAX_VALUE_BYTES, Row, Session, Target,
};
use unidb::value::{
    folded, hex_row, links, pretty_json, pretty_xml, relations, unfolded, value_sql,
};

// JSON is laid out without a change to what it says.
// GIVEN an object with a number no float holds, an escaped quote, an empty list and a short object
// WHEN it is formatted
// THEN every key has its line, and the short object stays on one
// AND the order of the keys, the number and the strings are as they were
#[test]
fn formats_json_as_it_is_written() {
    let text = r#" {"b":12345678901234567890.10,"a":"x\",{é","e":[],"utm":{"c":"winter","n":1},"s":[{"at":1},{"at":2}]} "#;

    assert_eq!(
        pretty_json(text).unwrap(),
        r#"{
  "b": 12345678901234567890.10,
  "a": "x\",{é",
  "e": [],
  "utm": { "c": "winter", "n": 1 },
  "s": [
    { "at": 1 },
    { "at": 2 }
  ]
}"#
    );
    assert_eq!(pretty_json("{}").unwrap(), "{}");
}

// Only whole JSON objects and lists count as JSON.
// GIVEN a number, a word, a cut object and a text that begins with a bracket
// WHEN they are formatted
// THEN none of them is taken for JSON
// AND a hostile depth does not take the memory
#[test]
fn leaves_other_text_alone() {
    for text in ["12", "\"word\"", "{\"a\": 1", "[draft] letter", ""] {
        assert_eq!(pretty_json(text), None, "{text}");
    }

    let deep = format!("{}{}", "[".repeat(1 << 20), "]".repeat(1 << 20));
    assert_eq!(pretty_json(&deep), None);
}

// A long text is broken to fit, and gives its own characters back.
// GIVEN lines longer than ten characters, with and without a space, and a line of exactly ten
// WHEN the text is broken at ten
// THEN a break stands behind a space where there is one
// AND any part of it copies without the breaks, and with the line breaks of its own
#[test]
fn breaks_long_lines_and_joins_them_again() {
    let text = "one two three\nabcdefghijklmnopé\n0123456789\n\nend";

    let (broken, breaks) = folded(text, 10);

    assert_eq!(
        broken,
        "one two \nthree\nabcdefghij\nklmnopé\n0123456789\n\nend"
    );
    assert_eq!(unfolded(&broken, 0..broken.len(), &breaks), text);
    assert_eq!(unfolded(&broken, 4..14, &breaks), "two three");
    assert_eq!(unfolded(&broken, 8..9, &breaks), "");
}

// A row of the hex view has the place, the bytes and their letters.
// GIVEN ten bytes
// WHEN both rows are shown
// THEN the letters of the short row stand under those of the full one
#[test]
fn shows_bytes_as_hex() {
    let bytes = b"\x89PNG\r\n\x1a\n\0A";

    assert_eq!(
        hex_row(bytes, 0),
        "00000000  89 50 4e 47 0d 0a 1a 0a  .PNG...."
    );
    assert_eq!(hex_row(bytes, 1), "00000008  00 41                    .A");
}

fn table(name: &str, columns: &[(&str, &str, Option<u32>)]) -> Table {
    Table {
        schema: "public".into(),
        name: name.into(),
        kind: ObjectKind::Table,
        estimated_rows: None,
        has_rowid: true,
        has_hidden_columns: false,
        columns: columns
            .iter()
            .map(|(name, type_name, key_place)| TableColumn {
                name: name.to_string(),
                type_name: type_name.to_string(),
                nullable: true,
                key_place: *key_place,
                is_invisible: false,
                fill: Fill::Anyone,
                has_order: true,
                values: Vec::new(),
            })
            .collect(),
    }
}

fn link(constraint: &str, from: (&str, &str), to: (&str, &str)) -> ForeignKey {
    ForeignKey {
        constraint: constraint.into(),
        schema: "public".into(),
        table: from.0.into(),
        column: from.1.into(),
        target_schema: "public".into(),
        target_table: to.0.into(),
        target_column: to.1.into(),
        has_collation: false,
    }
}

// The related rows are found by the values of the row.
// GIVEN orders that point to a customer by two columns, to a coupon by a NULL, and to a parent order
// AND items that point to orders
// WHEN the relations of one order are listed
// THEN the customer is one link with both columns, and the missing coupon is none
// AND items and child orders point here
#[test]
fn lists_what_a_row_points_to_and_what_points_here() {
    let orders = table(
        "orders",
        &[
            ("id", "bigint", Some(1)),
            ("shop", "text", None),
            ("customer", "integer", None),
            ("coupon", "integer", None),
            ("parent", "bigint", None),
        ],
    );
    let catalog = Catalog {
        tables: vec![
            orders.clone(),
            table(
                "customers",
                &[("shop", "text", Some(1)), ("no", "integer", Some(2))],
            ),
            table("coupons", &[("id", "integer", Some(1))]),
            table("items", &[("Order", "bigint", None)]),
        ],
        foreign_keys: vec![
            link("a", ("items", "Order"), ("orders", "id")),
            link("a", ("orders", "coupon"), ("coupons", "id")),
            link("b", ("orders", "shop"), ("customers", "shop")),
            link("b", ("orders", "customer"), ("customers", "no")),
            link("c", ("orders", "parent"), ("orders", "id")),
        ],
        ..Catalog::default()
    };
    let row = [
        ("id", Cell::Number("7".into())),
        ("shop", Cell::Text("O'Hara".into())),
        ("customer", Cell::Number("42".into())),
        ("coupon", Cell::Null),
        ("parent", Cell::Number("3".into())),
    ];

    let found = relations(
        &links(&catalog, &orders, Engine::Postgres),
        Engine::Postgres,
        |name| {
            row.iter()
                .find(|(own, _)| *own == name)
                .map(|(_, cell)| cell)
        },
    );

    let shown = |found: &[unidb::value::Related]| -> Vec<String> {
        found
            .iter()
            .map(|related| format!("{}: {}", related.table, related.filter))
            .collect()
    };
    assert_eq!(
        shown(&found.targets),
        ["customers: shop = 'O''Hara' and no = 42", "orders: id = 3"]
    );
    assert_eq!(
        shown(&found.sources),
        ["items: \"Order\" = 7", "orders: parent = 7"]
    );
}

// A literal follows the value, not the name of its type.
// GIVEN numbers and texts of three servers, a text with a backslash and one with a zero byte
// WHEN the filter of the related row is written
// THEN a text never turns into a number, nor a number into a text the server reads otherwise
// AND the literal of any text stays less than three times as long
#[test]
fn writes_literals_that_need_no_guess() {
    let filter = |engine, cell: Cell| {
        let here = table("here", &[("a", "paint", None)]);
        let catalog = Catalog {
            tables: vec![here.clone(), table("there", &[("b", "paint", Some(1))])],
            foreign_keys: vec![link("a", ("here", "a"), ("there", "b"))],
            ..Catalog::default()
        };
        let found = relations(&links(&catalog, &here, engine), engine, |_| Some(&cell));
        found.targets[0].filter.clone()
    };
    let number = |text: &str| Cell::Number(text.into());
    let text = |text: &str| Cell::Text(text.into());

    assert_eq!(filter(Engine::Postgres, text("1")), "b = '1'");
    assert_eq!(filter(Engine::Postgres, number("-1")), "b = -1");
    assert_eq!(filter(Engine::Postgres, number("0.1")), "b = '0.1'");
    assert_eq!(filter(Engine::Postgres, number("NaN")), "b = 'NaN'");
    assert_eq!(filter(Engine::MySql, number("1.50")), "b = 1.50");
    assert_eq!(
        filter(Engine::MySql, text("a\\b")),
        "b = _utf8mb4 x'615c62'"
    );
    assert_eq!(filter(Engine::Sqlite, number("1")), "b = 1");
    assert_eq!(filter(Engine::Sqlite, text("1")), "b = '1'");
    assert_eq!(filter(Engine::Sqlite, number("inf")), "b = 9e999");
    assert_eq!(
        filter(Engine::Sqlite, text("a\0b")),
        r"b = replace(replace(replace('a\0b', '\r', char(13)), '\0', char(0)), '\b', '\')"
    );

    let hostile = format!("\\{}{}", "r".repeat(8_000), "\r".repeat(8_000));
    for engine in [Engine::Postgres, Engine::MySql, Engine::Sqlite] {
        let literal = filter(engine, text(&hostile));
        assert!(literal.len() < 3 * hostile.len(), "{engine:?}");
    }
}

// The key that is pointed to decides what counts as equal.
// GIVEN pairs of SQLite tables whose columns differ in type or in collation
// AND rows that SQLite takes for children of one parent, and rows of another parent
// WHEN the related rows of the parent are read
// THEN they are the ones a check of the foreign key finds
#[tokio::test(flavor = "multi_thread")]
async fn finds_a_child_by_the_rules_of_its_parent() {
    let nocase = "text collate nocase";
    for (parent, child, keys, children, found) in [
        (nocase, "text", "'ABC'", "'abc', 'ABC'", 2),
        ("text", nocase, "'ABC', 'abc'", "'ABC', 'abc'", 1),
        ("integer", "text", "1, 2", "'01', '1', '2'", 2),
        ("numeric", "text", "0, 'abc'", "'abc', '0'", 1),
        ("text", "integer", "'1', '2'", "1, 2", 1),
        ("text", "text", "'a', 'b'", "'a', 'a', 'b'", 2),
        ("", "", "1, '1'", "1, '1', '1'", 1),
        ("", "integer", "1, 2", "1, 2", 1),
        ("any", "integer", "1, 2", "1, 2", 1),
    ] {
        let rows = |values: &str| format!("({})", values.replace(", ", "), ("));
        // The names are the ones the filter could mix up
        let (_dir, session) = sqlite(&format!(
            "pragma foreign_keys = on;
             create table parent (id {parent} primary key);
             create unique index other on parent (id collate binary);
             create table p (id {child} references parent);
             insert into parent values {};
             insert into p values {}",
            rows(keys),
            rows(children)
        ))
        .await;
        let catalog = Catalog::load(&session, Engine::Sqlite).await.unwrap();
        let table = catalog.table(Engine::Sqlite, "main", "parent").unwrap();
        let first = all(&session, "select id from parent order by rowid limit 1").await;

        let links = links(&catalog, table, Engine::Sqlite);
        let related = relations(&links, Engine::Sqlite, |_| Some(&first.rows[0][0]));

        let page = Page {
            filter: related.sources[0].filter.clone(),
            ..Page::default()
        };
        let table = catalog.table(Engine::Sqlite, "main", "p").unwrap();
        let sql = PageSql::new(table, Engine::Sqlite, &page).unwrap().text;
        let seen = all(&session, &sql).await;
        assert!(seen.is_complete(), "{sql}: {:?}", seen.end);
        assert_eq!(seen.rows.len(), found, "{parent}, {child}: {sql}");
    }
}

async fn sqlite(script: &str) -> (tempfile::TempDir, Session) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shop.db");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(script)
        .unwrap();
    let session = Session::open(Target::Sqlite(path), None, Access::ReadOnly)
        .await
        .unwrap();

    (dir, session)
}

// Reads the page as a table tab does, then every cut cell of it by itself
async fn cut_values(session: &Session, engine: Engine, name: &str) -> Vec<(Cell, Vec<Row>)> {
    let catalog = Catalog::load(session, engine).await.unwrap();

    cut_values_of(session, engine, &catalog, name).await
}

async fn cut_values_of(
    session: &Session,
    engine: Engine,
    catalog: &Catalog,
    name: &str,
) -> Vec<(Cell, Vec<Row>)> {
    let table = catalog
        .table(engine, &catalog.current_schema, name)
        .unwrap();
    let page = PageSql::new(table, engine, &Page::default()).unwrap();
    let seen = finish(&mut session.run_page(&page.text, Limits::of(1_000))).await;
    assert!(seen.is_complete(), "{name}: {:?}", seen.end);
    let width = seen.columns.len() - identity(table, engine).len();

    let mut values = Vec::new();
    for row in &seen.rows {
        let (row, hidden) = row.split_at(width);
        for (place, cell) in row.iter().enumerate() {
            let is_cut = match cell {
                Cell::CutText { .. } => true,
                Cell::Bytes { head, len, .. } => head.len() < *len,
                _ => false,
            };
            if !is_cut {
                continue;
            }
            let sql = value_sql(table, engine, &seen.columns[..width], row, hidden, place)
                .unwrap_or_else(|| panic!("{name}: nothing finds the row"));

            let found = finish(&mut session.run_value(&sql)).await;

            let start: String = sql.chars().take(300).collect();
            assert!(found.is_complete(), "{start}: {:?}", found.end);
            assert!(!found.rows.is_empty(), "{start}");
            values.push((cell.clone(), found.rows));
        }
    }

    values
}

async fn check(session: &Session, engine: Engine, name: &str) {
    let mut lengths = Vec::new();
    for (cut, found) in cut_values(session, engine, name).await {
        let (head, len) = match &cut {
            Cell::CutText { head, len } => (head.as_bytes(), *len),
            Cell::Bytes { head, len, .. } => (head.as_slice(), *len),
            other => panic!("{other:?}"),
        };
        let [row] = found.as_slice() else {
            panic!("{name}: {} rows", found.len());
        };
        let (shown, own_len) = match &row[0] {
            Cell::Text(text) => (text.as_bytes(), text.len()),
            Cell::CutText { head, len } => (head.as_bytes(), *len),
            Cell::Bytes { head, len, .. } => (head.as_slice(), *len),
            other => panic!("{name}: {other:?}"),
        };
        assert!(shown.starts_with(head), "{name}");
        assert_eq!(shown.len(), len.min(MAX_VALUE_BYTES), "{name}");
        match &row[1] {
            Cell::Null => assert_eq!(own_len, len, "{name}"),
            total => assert_eq!(*total, Cell::Number(len.to_string()), "{name}"),
        }
        lengths.push(len);
    }

    assert!(lengths.iter().any(|len| *len > MAX_VALUE_BYTES), "{name}");
    assert!(
        lengths
            .iter()
            .any(|len| (MAX_CELL_BYTES..MAX_VALUE_BYTES).contains(len)),
        "{name}"
    );
}

// The tree can be older than the table.
// GIVEN a table and a view that got columns after the catalog was read, in another connection
// AND rows whose values begin alike, and a new number that is the rowid of the other row
// WHEN the page and its long values are read
// THEN each value is the one of its own row
#[tokio::test(flavor = "multi_thread")]
async fn reads_rows_newer_than_the_catalog() {
    let (dir, session) = sqlite(
        "create table grown (id integer primary key, body text);
         insert into grown values
           (1, printf('%.100000c', 'x') || ' a'), (2, printf('%.100000c', 'x') || ' b');
         create view seen as select 'same' as category;",
    )
    .await;
    let catalog = Catalog::load(&session, Engine::Sqlite).await.unwrap();
    rusqlite::Connection::open(dir.path().join("shop.db"))
        .unwrap()
        .execute_batch(
            "alter table grown add column owner_id integer default 2;
             drop view seen;
             create view seen as select 'same' as category, id, body from grown;",
        )
        .unwrap();

    for name in ["grown", "seen"] {
        let words: Vec<_> = cut_values_of(&session, Engine::Sqlite, &catalog, name)
            .await
            .into_iter()
            .map(|(_, rows)| match rows.as_slice() {
                [row] => match &row[0] {
                    Cell::Text(text) => text.chars().last(),
                    other => panic!("{other:?}"),
                },
                _ => None,
            })
            .collect();
        assert_eq!(words, [Some('a'), Some('b')], "{name}");
    }
}

// The last word of each value, in the order of the page; none where several rows match
async fn endings(session: &Session, engine: Engine, name: &str) -> Vec<Option<String>> {
    cut_values(session, engine, name)
        .await
        .into_iter()
        .map(|(_, rows)| match rows.as_slice() {
            [row] => match &row[0] {
                Cell::Text(text) => text.rsplit(' ').next().map(str::to_string),
                other => panic!("{other:?}"),
            },
            _ => None,
        })
        .collect()
}

fn sorted(mut endings: Vec<Option<String>>) -> Vec<String> {
    endings.sort();
    endings
        .into_iter()
        .map(|ending| ending.unwrap_or_else(|| "?".into()))
        .collect()
}

// The rest of a value comes from its own row, however alike the rows are.
// GIVEN rows whose values begin alike and end each in its own word
// AND keys that differ only by type or behind a zero byte, keys that are NULL, columns that take the name of the rowid
// WHEN each value is read by itself
// THEN it ends in the word of its row, and where nothing tells two rows apart both are found
#[tokio::test(flavor = "multi_thread")]
async fn reads_the_value_of_the_very_row_on_sqlite() {
    let (_dir, session) = sqlite(
        "create table start (text text);
         insert into start values (printf('%.100000c', 'x') || ' ');
         create table mixed (k primary key, body text);
         insert into mixed select k, text || word from start, (select 1 as k, 'a' as word
           union all select '1', 'b' union all select null, 'c' union all select null, 'd');
         create table fixed (k primary key, body text) without rowid;
         insert into fixed select k, text || word from start, (select 1 as k, 'a' as word
           union all select '1', 'b' union all select x'31', 'c' union all select 0.1, 'd'
           union all select 'a', 'e' union all select 'a' || char(0) || 'b', 'f');
         create table shadow (rowid text, body text);
         insert into shadow select 'same', text || word from start, (select 'a' as word union all select 'b');
         create table taken (rowid text, _rowid_ text, OID text, body text);
         insert into taken select 'r', 'r', 'o', text || word from start, (select 'a' as word union all select 'b');
         create view seen as select 'v' as k, body from fixed where k = 0.1;
         create table zero (body text);
         insert into zero select printf('%.70000c', 'x') || char(0) || text || 'end' from start;
         create view zeros as select 'it''s \\' || replace(printf('%.3000c', 'x'), 'x', char(0)) || body as body from zero",
    )
    .await;

    let words = async |name| sorted(endings(&session, Engine::Sqlite, name).await);
    assert_eq!(words("mixed").await, ["a", "b", "c", "d"]);
    assert_eq!(words("fixed").await, ["a", "b", "c", "d", "e", "f"]);
    assert_eq!(words("shadow").await, ["a", "b"]);
    assert_eq!(words("taken").await, ["?", "?"]);
    assert_eq!(words("seen").await, ["d"]);
    assert_eq!(words("zero").await, ["end"]);
    assert_eq!(words("zeros").await, ["end"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn reads_the_value_of_the_very_row_on_postgres() {
    let session = prepare(
        "UNIDB_TEST_POSTGRES",
        &[
            "drop table if exists very_keyed cascade",
            "drop view if exists very_blank",
            "drop type if exists paint",
            "create type paint as enum ('1', '2')",
            "create table very_keyed (k paint, f real, data bytea, primary key (k, f, data), body text)",
            "insert into very_keyed values
               ('1', 0.1, '\\x005c', repeat('é', 50000) || ' a'), ('2', 0.1, '\\x005c', repeat('é', 50000) || ' b')",
            "create view very_blank as select note, repeat('x', 100000) || word as body
               from (values (null, ' a'), ('', ' b')) as rows (note, word)",
            "create view very_seen as select null::int as nothing, k = '1' as is_first, '10.0.0.1'::inet as at, * from very_keyed",
        ],
    )
    .await;

    for name in ["very_keyed", "very_seen", "very_blank"] {
        let words = sorted(endings(&session, Engine::Postgres, name).await);
        assert_eq!(words, ["a", "b"], "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn reads_the_value_of_the_very_row_on_mysql() {
    let session = prepare(
        "UNIDB_TEST_MYSQL",
        &[
            "drop table if exists very_loose",
            "create table very_loose (no int, name varchar(20), f float, j json, d datetime(6), b blob, body longtext)",
            "insert into very_loose values
               (1, 'a\\\\b', 0.1, '{}', '2026-01-02 03:04:05.6', x'00ff', concat(repeat('x', 100000), ' a')),
               (null, null, null, null, null, null, concat(repeat('x', 100000), ' b')),
               (3, 'twin', 0.1, null, null, null, concat(repeat('x', 100000), ' c')),
               (3, 'twin', 0.2, null, null, null, concat(repeat('x', 100000), ' d'))",
        ],
    )
    .await;

    let words = sorted(endings(&session, Engine::MySql, "very_loose").await);
    assert_eq!(words, ["?", "?", "a", "b"]);
}

// A length is told in the form the value arrives in.
// GIVEN a latin1 column whose text takes twice the bytes in UTF-8, more than 8 MB
// WHEN the value is read
// THEN the length is that of the UTF-8 text, so the cut one does not pass for whole
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn tells_the_length_in_utf8() {
    let session = prepare(
        "UNIDB_TEST_MYSQL",
        &[
            "drop table if exists value_latin",
            "create table value_latin (id int primary key, body longtext character set latin1)",
            "insert into value_latin values (1, repeat('é', 5000000)), (2, repeat('é', 50000))",
        ],
    )
    .await;

    check(&session, Engine::MySql, "value_latin").await;
}

// Bytes are bytes in both forms PostgreSQL writes them in.
// GIVEN a session with bytea_output = escape
// WHEN a zero, a backslash, a letter and a high byte are read
// THEN they come as four bytes
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn reads_escaped_bytes() {
    let session = open(&server("UNIDB_TEST_POSTGRES"), Access::Write).await;
    all(&session, "set bytea_output = 'escape'").await;

    let seen = all(&session, r"select '\x005c41ff'::bytea").await;

    let bytes = Cell::Bytes {
        head: vec![0, b'\\', b'A', 255],
        len: 4,
        is_text: false,
    };
    assert_eq!(seen.rows, [[bytes]]);
}

// A value the grid cuts is read whole, by the key of its row.
// GIVEN rows whose keys hold a quote and a backslash, and rows without a key
// AND values of 100,000 bytes and of more than 8 MB, as text and as bytes
// WHEN each cut value is read by itself
// THEN it comes whole up to 8 MB, and its length is the real one
// AND a function in the user's schema that matches a call more closely is not used
#[tokio::test(flavor = "multi_thread")]
async fn reads_a_cut_value_on_sqlite() {
    let (_dir, session) = sqlite(
        "create table keyed (name text primary key, no integer, body text, data blob);
             insert into keyed values
               ('it''s \\ 1', 1, printf('%.100000c', 'x'), zeroblob(100000)),
               ('two', 2, printf('%.9000000c', 'y'), zeroblob(9000000));
             create table loose (body text);
             insert into loose values (printf('%.100000c', 'x')), (printf('%.9000000c', 'y'))",
    )
    .await;

    check(&session, Engine::Sqlite, "keyed").await;
    check(&session, Engine::Sqlite, "loose").await;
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
async fn reads_a_cut_value_on_postgres() {
    let session = prepare(
        "UNIDB_TEST_POSTGRES",
        &[
            "drop table if exists value_keyed, value_loose, value_short",
            "create table value_short (id int primary key, body char(70000))",
            "insert into value_short values (1, repeat('x', 66000))",
            "create table value_keyed (name text, no integer, body text, data bytea, primary key (name, no))",
            "insert into value_keyed values
               ('it''s \\ 1', 1, repeat('x', 100000), decode(repeat('00ff', 50000), 'hex')),
               ('two', 2, repeat('y', 9000000), decode(repeat('00ff', 4500000), 'hex'))",
            "create table value_loose (body jsonb, long numeric)",
            "create or replace function convert_to(text, text) returns bytea language sql as 'select null::bytea'",
            "insert into value_loose select to_jsonb(repeat('x', size)), repeat('9', 100000)::numeric from unnest(array[100000, 9000000]) size",
        ],
    )
    .await;

    check(&session, Engine::Postgres, "value_keyed").await;
    check(&session, Engine::Postgres, "value_loose").await;

    // Its spaces are part of what the server sends
    let found = cut_values(&session, Engine::Postgres, "value_short").await;
    assert!(matches!(&found[0].1[0][0], Cell::Text(text) if text.len() == 70_000));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn reads_a_cut_value_on_mysql() {
    let session = prepare(
        "UNIDB_TEST_MYSQL",
        &[
            "drop table if exists value_keyed, value_invisible",
            "create table value_invisible (id int invisible auto_increment primary key, body longtext, parent int invisible, foreign key (parent) references value_invisible (id))",
            "insert into value_invisible (id, body) values (1, repeat('x', 100000)), (2, repeat('y', 9000000))",
            "create table value_keyed (name varchar(100), id binary(2), body longtext, data longblob, primary key (name, id))",
            "insert into value_keyed values
               ('it''s \\\\ 1', x'00ff', repeat('x', 100000), repeat(x'00ff', 50000)),
               ('two', x'0001', repeat('y', 9000000), repeat(x'00ff', 4500000))",
        ],
    )
    .await;

    check(&session, Engine::MySql, "value_keyed").await;
    check(&session, Engine::MySql, "value_invisible").await;

    let catalog = Catalog::load(&session, Engine::MySql).await.unwrap();
    let table = catalog
        .table(Engine::MySql, &catalog.current_schema, "value_invisible")
        .unwrap();
    let page = PageSql::new(table, Engine::MySql, &Page::default()).unwrap();
    let seen = all(&session, &page.text).await;
    let names: Vec<_> = seen.columns.iter().map(|column| &column.name).collect();
    assert_eq!(names, ["body", "id", "parent", "id"]);
}

// A FLOAT finds its row again, although MySQL takes 0.1 in a condition for another number.
// GIVEN a table with FLOAT keys and long texts, and a child that points to its rows
// WHEN a long text is read by the key of its row, and the filters between the two tables run
// THEN each finds one row
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn finds_a_row_by_a_float_on_mysql() {
    let session = prepare(
        "UNIDB_TEST_MYSQL",
        &[
            "drop table if exists float_child, float_parent",
            "create table float_parent (f float, g float(10, 2), body longtext, primary key (f, g))",
            "insert into float_parent values (0.1, 1234567.89, repeat('a', 100000)), (16777216, 0.1, repeat('b', 100000)),
               (7.038530691851209e-26, 0, repeat('c', 100000)), (1e20, 1, repeat('d', 100000)), (0.3, 1, repeat('e', 100000))",
            "create table float_child (id int primary key, f float, g float(10, 2), foreign key (f, g) references float_parent (f, g))",
            "insert into float_child select row_number() over (order by f), f, g from float_parent",
        ],
    )
    .await;

    let found = cut_values(&session, Engine::MySql, "float_parent").await;
    assert_eq!(found.len(), 5);
    for (head, rows) in &found {
        assert_eq!(rows.len(), 1, "{head:?}");
    }

    let catalog = Catalog::load(&session, Engine::MySql).await.unwrap();
    let here = |name: &str| {
        let schema = &catalog.current_schema;
        catalog.table(Engine::MySql, schema, name).unwrap()
    };
    for (from, to) in [
        ("float_child", "float_parent"),
        ("float_parent", "float_child"),
    ] {
        let links = links(&catalog, here(from), Engine::MySql);
        let seen = all(&session, &format!("select f, g from {from}")).await;
        assert_eq!(seen.rows.len(), 5);
        for row in &seen.rows {
            let cell = |name: &str| row.get(usize::from(name == "g"));
            let found = relations(&links, Engine::MySql, cell);
            let [related] = [found.targets, found.sources].concat().try_into().unwrap();
            let page = Page {
                filter: related.filter,
                ..Page::default()
            };
            let page = PageSql::new(here(to), Engine::MySql, &page).unwrap();
            let seen = all(&session, &page.text).await;
            assert_eq!(seen.rows.len(), 1, "{}: {:?}", page.text, seen.end);
        }
    }
}

// A document is laid out, and what only looks like one stays as it is.
// GIVEN a document with entities, a text of its own between tags, and texts that are no document
// WHEN each is laid out
// THEN the document has a line for every element and keeps its texts, and the others have no layout
#[test]
fn lays_out_xml() {
    assert_eq!(
        pretty_xml("<a><b x=\"1\">you &amp; me</b> <c/></a>").unwrap(),
        "<a>\n  <b x=\"1\">you &amp; me</b>\n  <c/>\n</a>"
    );
    for text in ["", "a < b", "<a>", "<a></b>", "<a/><b/>", "<a/> tail", "<"] {
        assert_eq!(pretty_xml(text), None, "{text}");
    }
}

// A row is found by a text that is not UTF-8, in a database of either encoding.
// GIVEN a key that is such a text, a row that points to it and a long value beside it
// WHEN the related rows are asked for, and the cut value is read
// THEN the one row that points there and the one pointed to are found
// AND the value comes whole, from the table and from a view without a key
// AND so does a long text that is not UTF-8 itself
#[tokio::test(flavor = "multi_thread")]
async fn finds_rows_by_a_broken_text() {
    for (encoding, key) in [("UTF-8", "636166e9"), ("UTF-16le", "610000d8")] {
        let (_dir, session) = sqlite(&format!(
            "pragma encoding = '{encoding}';
             create table p (code text primary key collate nocase, body text) without rowid;
             create table c (code text references p);
             insert into p values (cast(x'{key}' as text), printf('%.100000c', 'x')), ('a', 'b');
             insert into c values (cast(x'{key}' as text)), ('a');
             create view v as select code, body from p"
        ))
        .await;
        let catalog = Catalog::load(&session, Engine::Sqlite).await.unwrap();

        for (from, to) in [("p", "c"), ("c", "p")] {
            let table = catalog.table(Engine::Sqlite, "main", from).unwrap();
            let sql = format!("select code from {from} where length(code) > 1 or code <> 'a'");
            let first = all(&session, &sql).await;
            assert!(matches!(
                first.rows[0][0],
                Cell::Bytes { is_text: true, .. }
            ));
            let links = links(&catalog, table, Engine::Sqlite);
            let found = relations(&links, Engine::Sqlite, |_| Some(&first.rows[0][0]));
            let [related] = [found.targets, found.sources].concat().try_into().unwrap();
            let page = Page {
                filter: related.filter,
                ..Page::default()
            };
            let table = catalog.table(Engine::Sqlite, "main", to).unwrap();
            let sql = PageSql::new(table, Engine::Sqlite, &page).unwrap().text;
            let seen = all(&session, &sql).await;
            assert!(seen.is_complete(), "{sql}: {:?}", seen.end);
            assert_eq!(seen.rows.len(), 1, "{encoding}: {sql}");
        }

        for name in ["p", "v"] {
            let values = cut_values(&session, Engine::Sqlite, name).await;
            let [(_, rows)] = values.as_slice() else {
                panic!("{encoding} {name}: {} cut values", values.len());
            };
            let [row] = rows.as_slice() else {
                panic!("{encoding} {name}: {} rows", rows.len());
            };
            assert!(matches!(&row[0], Cell::Text(text) if text.len() == 100_000));
        }
    }

    // The cut of the second and third goes through a letter, and the last unit is half a pair
    let long = [
        ("UTF-8", format!("ff{}", "78".repeat(100_000)), 100_001),
        (
            "UTF-16le",
            format!("6100{}00d8", "e900".repeat(50_000)),
            100_004,
        ),
        (
            "UTF-16be",
            format!("0061{}d800", "00e9".repeat(50_000)),
            100_004,
        ),
    ];
    for (encoding, text, length) in long {
        let (_dir, session) = sqlite(&format!(
            "pragma encoding = '{encoding}';
             create table long (body text);
             insert into long values (cast(x'{text}' as text));
             create view v as select body from long"
        ))
        .await;
        for name in ["long", "v"] {
            let values = cut_values(&session, Engine::Sqlite, name).await;
            let [(_, rows)] = values.as_slice() else {
                panic!("{encoding} {name}: {} cut values", values.len());
            };
            assert!(
                matches!(&rows[0][0], Cell::Bytes { len, head, is_text: true } if *len == length && head.len() == length),
                "{encoding} {name}"
            );
        }
    }
}
