use std::fs;
use std::path::Path;

use serde_json::Value;
use unidb::layout::{Layout, LayoutFile, LeftPanel, Place, SavedQuery, SavedTab, SavedTable};

fn query(path: &Path, text: &str, saved: Option<&str>) -> SavedTab {
    SavedTab::Query(SavedQuery {
        connection_id: "till".into(),
        place: Place::File(path.to_path_buf()),
        text: text.into(),
        saved: saved.map(Into::into),
        line: 0,
        column: 3,
    })
}

// A tab without changes follows its file, and a changed one keeps what the user typed.
// GIVEN two files another program has changed, one behind a clean tab and one behind a changed tab
// WHEN the layout is read
// THEN the clean tab has the new text, and the changed one its own, with the text it was made from
// AND the sizes and the active tab are as they were written
#[test]
fn a_clean_tab_follows_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let clean = dir.path().join("clean.sql");
    let changed = dir.path().join("changed.sql");
    let mut layout = Layout {
        tabs: vec![
            query(&clean, "old", None),
            query(&changed, "mine", Some("old")),
        ],
        active: 1,
        ..Layout::default()
    };
    layout.tree.size = 301.5;
    let file = LayoutFile::new(dir.path().join("tabs/shop.json"));
    file.write(1, &layout).unwrap();
    fs::write(&clean, "new").unwrap();
    fs::write(&changed, "new").unwrap();

    let read = file.read(&dir.path().join("scratchpad.sql")).unwrap();

    layout.tabs[0] = query(&clean, "new", None);
    assert_eq!(read, layout);
}

// A file this version can not read is not taken for an empty one.
// GIVEN a layout that is cut in the middle
// WHEN it is read
// THEN the answer is an error
#[test]
fn a_broken_layout_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shop.json");
    fs::write(&path, r#"{"tabs": ["#).unwrap();

    let file = LayoutFile::new(path);

    assert!(file.read(&dir.path().join("scratchpad.sql")).is_err());
}

fn without_each_field(value: &Value) -> Vec<(String, Value)> {
    match value {
        Value::Object(fields) => fields
            .iter()
            .flat_map(|(name, field)| {
                let mut without = fields.clone();
                without.remove(name);
                let inner = without_each_field(field).into_iter().map(|(gone, field)| {
                    let mut fields = fields.clone();
                    fields.insert(name.clone(), field);
                    (gone, Value::Object(fields))
                });
                std::iter::once((name.clone(), Value::Object(without)))
                    .chain(inner)
                    .collect::<Vec<_>>()
            })
            .collect(),
        Value::Array(items) => (0..items.len())
            .flat_map(|place| {
                without_each_field(&items[place])
                    .into_iter()
                    .map(move |(gone, item)| {
                        let mut items = items.clone();
                        items[place] = item;
                        (gone, Value::Array(items))
                    })
            })
            .collect(),
        _ => Vec::new(),
    }
}

// A version that adds a field still reads the text the last one kept.
// GIVEN a layout with an unsaved query and a table
// WHEN any one field is missing from its file
// THEN the layout is read, with both tabs and the text of the query
#[test]
fn a_missing_field_loses_no_text() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shop.json");
    let file = LayoutFile::new(path.clone());
    let layout = Layout {
        tabs: vec![
            query(&dir.path().join("a.sql"), "mine", Some("old")),
            SavedTab::Table(SavedTable {
                connection_id: "till".into(),
                name: "items".into(),
                ..SavedTable::default()
            }),
        ],
        left: LeftPanel::History,
        ..Layout::default()
    };
    file.write(1, &layout).unwrap();
    let whole: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();

    let mut count = 0;
    for (gone, value) in without_each_field(&whole) {
        // These hold the text itself, or name the kind of a tab
        if ["tabs", "text", "saved", "Query", "Table", "File"].contains(&gone.as_str()) {
            continue;
        }
        fs::write(&path, value.to_string()).unwrap();

        let read = file.read(&dir.path().join("scratchpad.sql")).unwrap();

        assert_eq!(read.tabs.len(), 2, "without {gone}");
        let SavedTab::Query(query) = &read.tabs[0] else {
            panic!("without {gone}");
        };
        assert_eq!(&*query.text, "mine", "without {gone}");
        count += 1;
    }
    assert!(count > 15, "only {count} fields");
}

// A slow write does not pass for the newest one.
// GIVEN two layouts on their way to the file
// WHEN the newer one lands first
// THEN the older one says that it did not land, and the file has the newer one
#[test]
fn a_late_layout_tells_that_it_is_late() {
    let dir = tempfile::tempdir().unwrap();
    let file = LayoutFile::new(dir.path().join("shop.json"));
    let newer = Layout {
        untitled: 2,
        ..Layout::default()
    };

    assert!(file.write(2, &newer).unwrap());
    assert!(!file.write(1, &Layout::default()).unwrap());

    assert_eq!(
        file.read(&dir.path().join("scratchpad.sql")).unwrap(),
        newer
    );
}

// An unreadable scratchpad is not opened as an empty one, which would write itself over it.
// GIVEN a layout with the scratchpad before the active query, and Latin-1 bytes in its file
// WHEN the layout is read
// THEN only the query is there, still active, and the layout says why
#[test]
fn an_unreadable_scratchpad_stays_closed() {
    let dir = tempfile::tempdir().unwrap();
    let query = |place: Place| {
        SavedTab::Query(SavedQuery {
            connection_id: "till".into(),
            place,
            text: "".into(),
            saved: None,
            line: 0,
            column: 0,
        })
    };
    let untitled = query(Place::Untitled("Query 1".into()));
    let layout = Layout {
        tabs: vec![query(Place::Scratchpad), untitled.clone()],
        active: 1,
        ..Layout::default()
    };
    let file = LayoutFile::new(dir.path().join("shop.json"));
    file.write(1, &layout).unwrap();
    let scratchpad = dir.path().join("scratchpad.sql");
    fs::write(&scratchpad, b"select 'caf\xe9'").unwrap();

    let read = file.read(&scratchpad).unwrap();

    assert_eq!(read.tabs, [untitled]);
    assert_eq!(read.active, 0);
    assert!(read.problem.unwrap().contains("not UTF-8"));
}

// A scratchpad the program could write is opened again with its tab.
// GIVEN a layout with the scratchpad, and 17 MB in its file, which is over the cap of a query
// WHEN the layout is read
// THEN the tab is there with the whole text
#[test]
fn a_large_scratchpad_comes_back() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout {
        tabs: vec![SavedTab::Query(SavedQuery {
            place: Place::Scratchpad,
            ..SavedQuery::default()
        })],
        ..Layout::default()
    };
    let file = LayoutFile::new(dir.path().join("shop.json"));
    file.write(1, &layout).unwrap();
    let scratchpad = dir.path().join("scratchpad.sql");
    let size = 17 * 1024 * 1024;
    fs::write(&scratchpad, "x".repeat(size)).unwrap();

    let read = file.read(&scratchpad).unwrap();

    assert!(matches!(&read.tabs[..], [SavedTab::Query(query)] if query.text.len() == size));
}

// A query file that can not be read is told, and its tab keeps the text.
// GIVEN a clean tab whose file became Latin-1
// WHEN the layout is read
// THEN the tab has its last text, unsaved, and the layout names the file
#[test]
fn an_unreadable_query_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.sql");
    let layout = Layout {
        tabs: vec![query(&path, "mine", None)],
        ..Layout::default()
    };
    let file = LayoutFile::new(dir.path().join("shop.json"));
    file.write(1, &layout).unwrap();
    fs::write(&path, b"select 'caf\xe9'").unwrap();

    let read = file.read(&dir.path().join("scratchpad.sql")).unwrap();

    assert_eq!(read.tabs, [query(&path, "mine", Some(""))]);
    assert!(read.problem.unwrap().contains("a.sql"));
}
