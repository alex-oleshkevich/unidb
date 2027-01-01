use std::fmt;
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use unicode_width::UnicodeWidthStr as _;

use crate::db::{Cell, Column, Row};
use crate::settings::{Setting, Settings};
use crate::value::is_number;

const SHOWN_CHARS: usize = 300;
const SHOWN_BYTES: usize = 32;
// MySQL writes a number outside of them with its power of ten
const PLAIN_POWERS: Range<i32> = -15..15;

// One line, however the value is written
pub fn line(text: &str) -> String {
    text.chars()
        .take(SHOWN_CHARS)
        .map(|next| if next.is_control() { ' ' } else { next })
        .collect()
}

pub fn shown(cell: &Cell) -> String {
    match cell {
        Cell::Null => "NULL".to_string(),
        Cell::Number(text) | Cell::Text(text) => line(text),
        Cell::CutText { head, .. } => format!("{}…", line(head)),
        Cell::Bytes { head, len, .. } => {
            let hex = hex::encode(&head[..head.len().min(SHOWN_BYTES)]);
            let more = if *len > SHOWN_BYTES { "…" } else { "" };
            format!("0x{hex}{more}")
        }
    }
}

// How the cells of a table are written, by the settings
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellStyle {
    null: String,
    // In pixels; the columns are as wide as their text
    pub code_size: u32,
    is_grouped: bool,
    // None for the time as the server writes it
    zone: Option<TimeZone>,
}

impl Default for CellStyle {
    fn default() -> Self {
        Self::of(&Settings::default())
    }
}

impl CellStyle {
    pub fn of(settings: &Settings) -> Self {
        Self {
            null: settings.text(Setting::NullText),
            code_size: settings.number(Setting::CodeSize),
            is_grouped: settings.is_on(Setting::ThousandsSeparator),
            zone: (settings.text(Setting::Dates) == "local").then(zone),
        }
    }

    pub fn shown(&self, cell: &Cell, type_name: &str) -> String {
        match cell {
            Cell::Null => self.null.clone(),
            Cell::Number(text) if self.is_grouped => grouped_number(&line(text)),
            Cell::Text(text) if type_name == "timestamptz" => self
                .zone
                .as_ref()
                .and_then(|zone| local_time(text, zone))
                .unwrap_or_else(|| shown(cell)),
            cell => shown(cell),
        }
    }
}

static ZONE: Mutex<Option<TimeZone>> = Mutex::new(None);

// The zone of the system is in a file, so this stays off the main thread
pub fn read_zone() {
    let zone = TimeZone::system();
    *ZONE.lock().unwrap_or_else(PoisonError::into_inner) = Some(zone);
}

// As it was read the last time
pub fn zone() -> TimeZone {
    let known = ZONE.lock().unwrap_or_else(PoisonError::into_inner);

    known.clone().unwrap_or_else(TimeZone::system)
}

// None for infinity and for years no calendar here has
pub fn local_time(text: &str, zone: &TimeZone) -> Option<String> {
    let time: Timestamp = text.parse().ok()?;

    Some(
        time.to_zoned_datetime(zone.clone())
            .strftime("%Y-%m-%d %H:%M:%S%.f%:z")
            .to_string(),
    )
}

// 1e9, NaN and the like stay as they are
fn grouped_number(text: &str) -> String {
    let (sign, rest) = text
        .strip_prefix('-')
        .map_or(("", text), |rest| ("-", rest));
    let whole = rest.split('.').next().unwrap_or(rest);
    let is_plain = |text: &str| {
        text.bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
    };
    if whole.is_empty() || !is_plain(rest) {
        return text.to_string();
    }

    format!("{sign}{}{}", grouped_digits(whole), &rest[whole.len()..])
}

// The fewest digits that read as the same number, in the form MySQL writes them
pub fn shortest<T: fmt::Display + fmt::LowerExp>(number: T) -> String {
    let scientific = format!("{number:e}");
    let (digits, power) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let power = power.parse::<i32>().unwrap_or_default();
    let digits = digits.bytes().filter(u8::is_ascii_digit).count();

    // A long number with a fraction stays plain too
    let has_fraction = power >= 0 && digits > power as usize + 1;
    if PLAIN_POWERS.contains(&power) || has_fraction {
        number.to_string()
    } else {
        scientific
    }
}

pub fn grouped(number: usize) -> String {
    grouped_digits(&number.to_string())
}

fn grouped_digits(digits: &str) -> String {
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }

    text
}

// The rows as aligned columns, as many of them as fit into max_bytes
pub fn table(
    columns: &[Column],
    order: &[usize],
    rows: &[Arc<Row>],
    total: usize,
    max_bytes: usize,
) -> String {
    let names: Vec<String> = order
        .iter()
        .map(|column| {
            let column = &columns[*column];
            let sign = if column.is_rounded() {
                " (rounded)"
            } else {
                ""
            };
            line(&column.name) + sign
        })
        .collect();
    let numbers: Vec<bool> = order
        .iter()
        .map(|column| is_number(&columns[*column].type_name))
        .collect();
    let mut widths: Vec<usize> = names.iter().map(|name| name.width()).collect();
    // A mark of no width still takes bytes, so those beyond the width are counted apart
    let spare = |text: &String| text.len().saturating_sub(text.width());
    let mut spare_bytes: usize = names.iter().map(spare).sum();
    let line_bytes = |widths: &[usize]| widths.iter().sum::<usize>() + 3 * widths.len();
    let is_headed = 2 * line_bytes(&widths) + spare_bytes <= max_bytes;
    let mut cells = Vec::new();
    for row in rows {
        let next: Vec<String> = order.iter().map(|column| shown(&row[*column])).collect();
        let wider: Vec<usize> = widths
            .iter()
            .zip(&next)
            .map(|(width, text)| (*width).max(text.width()))
            .collect();
        // Padding makes every line as long as the longest
        let with_next = spare_bytes + next.iter().map(spare).sum::<usize>();
        if (cells.len() + 3) * line_bytes(&wider) + with_next > max_bytes {
            break;
        }
        spare_bytes = with_next;
        widths = wider;
        cells.push(next);
    }

    let write = |values: &[String], numbers: &[bool]| {
        let padded: Vec<String> = values
            .iter()
            .zip(&widths)
            .enumerate()
            .map(|(place, (value, width))| {
                let space = " ".repeat(width.saturating_sub(value.width()));
                if numbers.get(place) == Some(&true) {
                    format!(" {space}{value} ")
                } else {
                    format!(" {value}{space} ")
                }
            })
            .collect();
        padded.join("|").trim_end().to_string() + "\n"
    };
    let rule: Vec<String> = widths.iter().map(|width| "-".repeat(width + 2)).collect();

    let mut text = String::new();
    if is_headed {
        text.push_str(&write(&names, &[]));
        text.push_str(&rule.join("+"));
        text.push('\n');
    }
    for row in &cells {
        text.push_str(&write(row, &numbers));
    }
    text.push_str(&match (cells.len(), total) {
        (1, 1) => "(1 row)".to_string(),
        (written, total) if written == total => format!("({} rows)", grouped(total)),
        (written, total) => format!("(first {} of {} rows)", grouped(written), grouped(total)),
    });

    text
}
