use std::fs;
use std::path::Path;

use unidb::layout::{Layout, LayoutFile, Place, SavedQuery, SavedTab};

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
