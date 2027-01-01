use std::sync::Arc;

use jiff::tz::TimeZone;
use unidb::db::{Cell, Column, Row};
use unidb::settings::{Layer, Setting, Settings, Value};
use unidb::text::{CellStyle, local_time, table};

fn column(name: &str, type_name: &str) -> Column {
    Column {
        name: name.into(),
        type_name: type_name.into(),
    }
}

fn rows(values: &[(&str, &str)]) -> Vec<Arc<Row>> {
    values
        .iter()
        .map(|(id, name)| {
            Arc::new(vec![
                Cell::Number(id.to_string()),
                Cell::Text(name.to_string()),
            ])
        })
        .collect()
}

// Rows read as aligned columns, numbers to the right, whatever the value holds.
// GIVEN the columns id and name, and names with a wide letter and a line break
// WHEN both columns are written as text
// THEN every "|" stands under the one above it
// AND the line break does not start a new line
#[test]
fn writes_rows_as_aligned_text() {
    let columns = [column("id", "int8"), column("name", "text")];
    let rows = rows(&[("7", "茶"), ("1204", "two\nlines")]);

    let text = table(&columns, &[0, 1], &rows, 2, 1_000);

    assert_eq!(
        text,
        " id   | name\n------+-----------\n    7 | 茶\n 1204 | two lines\n(2 rows)"
    );
}

// A text too long to show says which part of the rows it holds.
// GIVEN 500 loaded rows and room for 200 bytes of text
// WHEN they are written as text
// THEN the text keeps to the room
// AND its last line names how many of the 500 rows it shows
#[test]
fn cuts_a_long_text_and_says_so() {
    let columns = [column("id", "int8"), column("name", "text")];
    let rows = rows(&[("1", "a"); 500]);

    let text = table(&columns, &[1, 0], &rows, 500, 200);

    let footer = text.lines().last().unwrap();
    let written = text.lines().count() - 3;
    assert!(text.len() < 250, "{}", text.len());
    assert!(written > 0);
    assert_eq!(footer, format!("(first {written} of 500 rows)"));
}

// The room is counted in bytes, whatever width the letters have on screen.
// GIVEN 20 columns and 100 rows of 300 combining marks each, which take no width
// WHEN they are written with room for 100,000 bytes
// THEN the text keeps to the room, the footer aside
// AND names too long for the room leave only the footer
#[test]
fn counts_bytes_not_screen_width() {
    let marks = "\u{301}".repeat(300);
    let columns = vec![column(&marks, "text"); 20];
    let order: Vec<usize> = (0..20).collect();
    let row = Arc::new(vec![Cell::Text(marks.clone()); 20]);
    let rows = vec![row; 100];

    let text = table(&columns, &order, &rows, 100, 100_000);

    let footer = text.lines().last().unwrap();
    assert!(footer.starts_with("(first "), "{footer}");
    assert!(text.len() <= 100_000 + footer.len(), "{}", text.len());
    assert!(text.lines().count() > 3);
    assert_eq!(
        table(&columns, &order, &rows, 100, 1_000),
        "(first 0 of 100 rows)"
    );
}

// The settings change how a cell is written, not what is copied.
// GIVEN a style with another text for NULL and with separated thousands
// WHEN cells are written
// THEN NULL has the text, plain numbers have commas, and other numbers stay
#[test]
fn a_style_writes_the_cells() {
    let mut user = Layer::default();
    user.set(Setting::NullText, Some(Value::Text("none".into())));
    user.set(Setting::ThousandsSeparator, Some(Value::Switch(true)));
    let style = CellStyle::of(&Settings {
        user,
        project: Layer::default(),
    });

    assert_eq!(style.shown(&Cell::Null, "text"), "none");
    for (number, written) in [
        ("999", "999"),
        ("-1234567.8901", "-1,234,567.8901"),
        ("1e9", "1e9"),
        ("NaN", "NaN"),
    ] {
        assert_eq!(
            style.shown(&Cell::Number(number.into()), "numeric"),
            written
        );
    }
}

// A moment is shown in the time of this computer, with the zone it is in.
// GIVEN moments as PostgreSQL writes them, and a zone in winter and in summer
// WHEN they are written in that zone
// THEN the hour and the offset are those of the zone, and what is no moment has no text
#[test]
fn writes_the_local_time() {
    let zone = TimeZone::get("Europe/Warsaw").unwrap();

    for (server, local) in [
        ("2026-12-31 23:30:00+00", "2027-01-01 00:30:00+01:00"),
        (
            "2026-07-01 10:00:00.25+05:30",
            "2026-07-01 06:30:00.25+02:00",
        ),
    ] {
        assert_eq!(local_time(server, &zone).unwrap(), local);
    }
    for text in ["infinity", "0044-03-15 12:00:00+00 BC", ""] {
        assert_eq!(local_time(text, &zone), None, "{text}");
    }
}

// A number that the server rounded is not taken for the stored one.
// GIVEN a column whose FLOAT came rounded, and one that came whole
// WHEN the result is written as text
// THEN only the name of the first one says so
#[test]
fn a_rounded_column_says_so() {
    let columns = [column("reading", "float (rounded)"), column("id", "float")];
    let row = Arc::new(vec![
        Cell::Number("16777200".into()),
        Cell::Number("1".into()),
    ]);

    let text = table(&columns, &[0, 1], &[row], 1, 1_000);

    assert!(text.starts_with(" reading (rounded) | id\n"), "{text}");
}
