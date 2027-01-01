use std::sync::Arc;

use jiff::tz::TimeZone;
use unidb::db::{Cell, Column, Row};
use unidb::settings::{Layer, Setting, Settings, Value};
use unidb::text::{CellStyle, local_time, table};
use unidb::visible::{changed, message_line, short, visible};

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

// Text that differs only by what is not drawn is written differently.
// GIVEN the names "shop" and "shop" with an invisible character in it
// WHEN both are written for a person who decides by them
// THEN they differ
// AND two different invisible characters differ from each other
// AND a text that spells a mark out differs from the text that is marked
#[test]
fn invisible_characters_are_marked() {
    let odd = [
        "shop\u{34f}",
        "shop\u{200b}",
        "shop\u{3164}",
        "shop\u{fe0f}",
        "shop\u{e0041}",
        "shop\u{e000}",
        "shop\u{2800}",
        "shop\u{1d159}",
        "shop\u{1}",
        "shop ",
        " shop",
        "shop\u{a0}",
        "shop\u{3000}",
        "sh\u{200c}op",
        "sh\u{200d}op",
        "\u{301}shop",
        "shop \u{301}",
        "sho\u{301}\u{301}p",
        "sho\u{338}\u{335}\u{338}p",
        "shop⟨U+034F⟩",
    ];
    let mut written: Vec<String> = odd.iter().map(|name| visible(name)).collect();
    written.extend(["shop", "shóp", "shop \u{2d}"].map(visible));
    for (index, name) in written.iter().enumerate() {
        assert!(!written[..index].contains(name), "{name:?} twice");
    }
    assert_eq!(visible("shop\u{34f}"), "shop⟨U+034F⟩");
    assert_ne!(visible("😀\u{200d}😀"), visible("😀😀"));
    assert_ne!(visible("❤\u{fe0f}\u{fe0f}"), visible("❤\u{fe0f}"));
}

// Ordinary text of any language is written as it is.
// GIVEN names in Cyrillic, Arabic, Persian, Hindi, Thai, Japanese and with emoji
// WHEN they are written for a person who decides by them
// THEN nothing in them is changed
#[test]
fn ordinary_text_stays_as_it_is() {
    for name in [
        "prod db (eu)",
        "Магазин",
        "cafe\u{301}",
        "قاعدة البيانات",
        "مُحَمَّد \u{600}١٢",
        "می\u{200c}روم",
        "हिन्दी डेटाबेस",
        "राष्ट्र लक्ष्मी মন্ত্রী",
        "क्\u{200d}ष",
        "क्\u{200c}ष",
        "র\u{200d}\u{9cd}যাম",
        "ที่นี่",
        "データベース",
        "❤\u{fe0f} 👍🏽 👩\u{200d}⚕\u{fe0f} 👨\u{200d}👩\u{200d}👧 1\u{fe0f}\u{20e3} 🇵🇱",
        "🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
    ] {
        assert_eq!(visible(name), name);
    }
}

// A long value that is cut still shows what is not drawn in it.
// GIVEN a host of 200 characters with U+034F in the middle
// WHEN it is cut to 72 characters
// THEN the mark is still there
#[test]
fn a_cut_value_keeps_its_marks() {
    let host = format!("{}\u{34f}{}", "a".repeat(100), "b".repeat(100));
    assert!(short(&host, 72).contains("⟨U+034F⟩"));
    assert_eq!(short(&"a".repeat(100), 10), "aaaaa…aaaaa");
}

// The two values of a changed row never look alike for want of a glyph.
// GIVEN a value and the same value with a joiner, a selector or a space that may draw nothing
// WHEN they are written as the row of a thing that changed
// THEN they differ
#[test]
fn a_changed_row_takes_nothing_on_trust() {
    for (before, after) in [
        ("हिन्दी", "हिन्\u{200d}दी"),
        ("தமிழ்நாடு", "தமிழ்\u{200c}நாடு"),
        ("shop©", "shop©\u{fe0f}"),
        ("ی\u{64e}\u{200c}ر", "ی\u{200c}\u{64e}ر"),
        ("/srv/production-database", "/srv/production- database"),
    ] {
        let (before_shown, after_shown) = changed(before, after);
        assert!(
            before_shown.contains("⟨U+") || after_shown.contains("⟨U+"),
            "{before:?} {after:?}"
        );
    }
    assert_eq!(changed("Not verified", "Verified").0, "Not verified");
}

// A message keeps its indent and marks what else is not drawn.
// GIVEN a line of an SSH question indented with spaces, with U+200B in it
// WHEN it is written for the dialog
// THEN the indent is four spaces and the mark is there
#[test]
fn a_message_keeps_its_indent() {
    assert_eq!(
        message_line("\tknown\u{200b}_hosts:12 \r"),
        "    known⟨U+200B⟩_hosts:12"
    );
}
