use std::ops::Range;

use quick_xml::events::{BytesText, Event};
use quick_xml::{Reader, Writer};
use serde::de::IgnoredAny;

use crate::browse::identity;
use crate::catalog::{Catalog, ForeignKey, Table, TableColumn};
use crate::completion::quoted;
use crate::db::{Cell, Column, Engine, MAX_VALUE_BYTES};
use crate::text::shortest;

const INDENT: usize = 2;
// A list or an object of plain values up to this long stays on its line
const INLINE_CHARS: usize = 60;
// Indents grow with the depth, so a small hostile text could take all the memory
const MAX_PRETTY_BYTES: usize = 4 * MAX_VALUE_BYTES;
pub const HEX_ROW_BYTES: usize = 8;
const MAX_DECIMAL_DIGITS: usize = 65;

pub fn pretty(text: &str) -> Option<String> {
    pretty_json(text).or_else(|| pretty_xml(text))
}

// None for anything but one well-formed document
pub fn pretty_xml(text: &str) -> Option<String> {
    if !text.trim_start().starts_with('<') {
        return None;
    }

    let mut reader = Reader::from_str(text);
    let mut writer = Writer::new_with_indent(Vec::new(), b' ', INDENT);
    let mut depth = 0;
    let mut roots = 0;
    // The reader cuts a text at every &name;
    let mut words = String::new();
    loop {
        let event = reader.read_event().ok()?;
        match &event {
            Event::Text(text) => {
                words.push_str(std::str::from_utf8(text).ok()?);
                continue;
            }
            Event::GeneralRef(name) => {
                words.push('&');
                words.push_str(std::str::from_utf8(name).ok()?);
                words.push(';');
                continue;
            }
            _ => {}
        }

        if !words.trim().is_empty() {
            if depth == 0 {
                return None;
            }
            let text = BytesText::from_escaped(words.as_str());
            writer.write_event(Event::Text(text)).ok()?;
        }
        words.clear();
        match &event {
            Event::Start(_) => {
                roots += usize::from(depth == 0);
                depth += 1;
            }
            Event::Empty(_) => roots += usize::from(depth == 0),
            Event::End(_) => depth -= 1,
            Event::Eof => break,
            _ => {}
        }
        writer.write_event(event).ok()?;
        if writer.get_ref().len() > MAX_PRETTY_BYTES {
            return None;
        }
    }
    if depth != 0 || roots != 1 {
        return None;
    }

    String::from_utf8(writer.into_inner()).ok()
}

// None for anything but a JSON object or list; keys, numbers and strings stay as they are written
pub fn pretty_json(text: &str) -> Option<String> {
    if !text.trim_start().starts_with(['{', '[']) {
        return None;
    }
    serde_json::from_str::<IgnoredAny>(text).ok()?;

    let bytes = text.as_bytes();
    let mut pretty = String::with_capacity(text.len() + text.len() / 2);
    let mut depth = 0;
    let mut at = 0;
    while at < bytes.len() {
        if pretty.len() > MAX_PRETTY_BYTES {
            return None;
        }

        let new_line = |pretty: &mut String, depth: usize| {
            pretty.push('\n');
            pretty.extend(std::iter::repeat_n(' ', depth * INDENT));
        };
        let mut end = at + 1;
        match bytes[at] {
            b'"' => {
                end = string_end(bytes, at);
                pretty.push_str(&text[at..end]);
            }
            open @ (b'{' | b'[') => {
                let line = inline(text, at).filter(|(line, _)| depth > 0 || line.len() == 2);
                if let Some((line, line_end)) = line {
                    pretty.push_str(&line);
                    end = line_end;
                } else {
                    depth += 1;
                    pretty.push(char::from(open));
                    new_line(&mut pretty, depth);
                }
            }
            close @ (b'}' | b']') => {
                depth -= 1;
                new_line(&mut pretty, depth);
                pretty.push(char::from(close));
            }
            b',' => {
                pretty.push(',');
                new_line(&mut pretty, depth);
            }
            b':' => pretty.push_str(": "),
            space if space.is_ascii_whitespace() => {}
            plain => pretty.push(char::from(plain)),
        }
        at = end;
    }

    Some(pretty)
}

// The text with its long lines broken at the last space that fits, and where each break stands
pub fn folded(text: &str, columns: usize) -> (String, Vec<usize>) {
    let columns = columns.max(1);
    let mut folded = String::with_capacity(text.len() + text.len() / columns);
    let mut breaks = Vec::new();
    let mut start = 0;
    let mut space = None;
    let mut count = 0;
    for (at, next) in text.char_indices() {
        if count == columns && next != '\n' {
            let end = space.unwrap_or(at);
            folded.push_str(&text[start..end]);
            breaks.push(folded.len());
            folded.push('\n');
            start = end;
            space = None;
            count = text[start..at].chars().count();
        }
        count = if next == '\n' { 0 } else { count + 1 };
        match next {
            '\n' => space = None,
            ' ' => space = Some(at + 1),
            _ => {}
        }
    }
    folded.push_str(&text[start..]);

    (folded, breaks)
}

// A part of a folded text as it was before the breaks
pub fn unfolded(folded: &str, range: Range<usize>, breaks: &[usize]) -> String {
    let first = breaks.partition_point(|at| *at < range.start);
    let last = breaks.partition_point(|at| *at < range.end);
    let mut text = String::with_capacity(range.len());
    let mut start = range.start;
    for at in &breaks[first..last] {
        text.push_str(&folded[start..*at]);
        start = at + 1;
    }
    text.push_str(&folded[start..range.end]);

    text
}

// The whole container on one line, and where it ends; none when it is long or holds another one
fn inline(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let is_object = bytes[start] == b'{';
    let mut line = String::new();
    let mut at = start + 1;
    loop {
        if line.len() > INLINE_CHARS {
            return None;
        }

        match bytes[at] {
            b'"' => {
                let end = string_end(bytes, at);
                line.push_str(&text[at..end]);
                at = end;
                continue;
            }
            b'{' | b'[' => return None,
            b'}' | b']' => break,
            b',' => line.push_str(", "),
            b':' => line.push_str(": "),
            space if space.is_ascii_whitespace() => {}
            plain => line.push(char::from(plain)),
        }
        at += 1;
    }

    let line = match (is_object, line.is_empty()) {
        (true, true) => "{}".to_string(),
        (true, false) => format!("{{ {line} }}"),
        (false, _) => format!("[{line}]"),
    };
    Some((line, at + 1))
}

fn string_end(bytes: &[u8], start: usize) -> usize {
    let mut at = start + 1;
    while bytes[at] != b'"' {
        at += if bytes[at] == b'\\' { 2 } else { 1 };
    }

    at + 1
}

pub fn hex_row(bytes: &[u8], row: usize) -> String {
    let start = row * HEX_ROW_BYTES;
    let bytes = &bytes[start..bytes.len().min(start + HEX_ROW_BYTES)];
    let digits: Vec<String> = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let text: String = bytes
        .iter()
        .map(|byte| match byte {
            b' '..=b'~' => char::from(*byte),
            _ => '.',
        })
        .collect();

    format!("{start:08x}  {:<23}  {text}", digits.join(" "))
}

// The mysql and sqlite3 programs drop a carriage return of a file they read, and end at a zero byte
fn text_literal(text: &str, engine: Engine) -> String {
    match engine {
        Engine::Postgres if text.contains(['\\', '\r']) => {
            let escaped = text.replace('\\', "\\\\").replace('\r', "\\r");
            format!("E'{}'", escaped.replace('\'', "''"))
        }
        // What a backslash means between quotes depends on the server's sql_mode
        Engine::MySql if text.contains(['\\', '\r', '\0']) => {
            format!("_utf8mb4 x'{}'", hex::encode(text))
        }
        // Programs before 3.50 have no unistr
        Engine::Sqlite if text.contains(['\r', '\0']) => {
            let escaped = text
                .replace('\\', "\\b")
                .replace('\r', "\\r")
                .replace('\0', "\\0")
                .replace('\'', "''");
            format!(
                r"replace(replace(replace('{escaped}', '\r', char(13)), '\0', char(0)), '\b', '\')"
            )
        }
        _ => format!("'{}'", text.replace('\'', "''")),
    }
}

fn number_literal(text: &str, engine: Engine) -> String {
    let is_bare = match engine {
        Engine::Sqlite => {
            return match text {
                "inf" => "9e999".to_string(),
                "-inf" => "-9e999".to_string(),
                _ => text.to_string(),
            };
        }
        // 0.1 is a numeric there, and no real equals it; between quotes it takes the type it meets
        Engine::Postgres => is_plain_number(text) && !text.contains('.'),
        // It cuts a longer one to this length
        Engine::MySql => is_plain_number(text) && text.len() <= MAX_DECIMAL_DIGITS,
    };

    if is_bare {
        text.to_string()
    } else {
        format!("'{text}'")
    }
}

fn bytes_literal(bytes: &[u8], engine: Engine) -> String {
    let digits = hex::encode(bytes);
    match engine {
        Engine::Postgres => format!("E'\\\\x{digits}'"),
        Engine::MySql | Engine::Sqlite => format!("x'{digits}'"),
    }
}

// The UTF-16 units of a text with half of a surrogate pair, which is how SQLite reads one out of a
// database in UTF-16. None for any other bytes
fn surrogate_units(bytes: &[u8]) -> Option<Vec<u16>> {
    let mut units = Vec::new();
    let mut rest = bytes;
    while let Err(error) = str::from_utf8(rest) {
        let (valid, broken) = rest.split_at(error.valid_up_to());
        let [0xed, high @ 0xa0..=0xbf, low @ 0x80..=0xbf, after @ ..] = broken else {
            return None;
        };
        units.extend(str::from_utf8(valid).ok()?.encode_utf16());
        units.push(0xd000 | u16::from(high & 0x3f) << 6 | u16::from(low & 0x3f));
        rest = after;
    }
    units.extend(str::from_utf8(rest).ok()?.encode_utf16());

    Some(units)
}

// A text of SQLite that is not UTF-8. A cast reads the bytes in the encoding of the database
fn broken_text_literal(bytes: &[u8]) -> String {
    let cast = |bytes: &[u8]| format!("cast(x'{}' as text)", hex::encode(bytes));
    let Some(units) = surrogate_units(bytes) else {
        return cast(bytes);
    };
    let little: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    let big: Vec<u8> = units.iter().flat_map(|unit| unit.to_be_bytes()).collect();

    format!(
        "case (select encoding from pragma_encoding) when 'UTF-16le' then {} \
         when 'UTF-16be' then {} else {} end",
        cast(&little),
        cast(&big),
        cast(bytes)
    )
}

// Without the letter that the cut went through
fn whole_letters(head: &[u8]) -> &[u8] {
    let Some(last) = head.iter().rposition(|byte| byte & 0xc0 != 0x80) else {
        return head;
    };
    let width = match head[last] {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    };

    if head.len() - last < width {
        &head[..last]
    } else {
        head
    }
}

// None for a value that was cut, and for NULL, which nothing equals
pub(crate) fn literal(cell: &Cell, engine: Engine) -> Option<String> {
    match cell {
        Cell::Number(text) => Some(number_literal(text, engine)),
        Cell::Text(text) => Some(text_literal(text, engine)),
        Cell::Bytes { head, len, is_text } if head.len() == *len => Some(if *is_text {
            broken_text_literal(head)
        } else {
            bytes_literal(head, engine)
        }),
        Cell::Null | Cell::CutText { .. } | Cell::Bytes { .. } => None,
    }
}

// What finds the value in its column. MySQL compares a FLOAT as a DOUBLE, where 0.1 is another
// number than the one the FLOAT holds
fn sought(cell: &Cell, type_name: &str, engine: Engine) -> Option<String> {
    let float = match cell {
        Cell::Number(text) if engine == Engine::MySql && type_name.starts_with("float") => {
            text.parse::<f32>().ok()
        }
        _ => None,
    };

    match float {
        Some(float) => Some(number_literal(&shortest(f64::from(float)), engine)),
        None => literal(cell, engine),
    }
}

fn is_plain_number(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);

    digits.starts_with(|first: char| first.is_ascii_digit())
        && digits.ends_with(|last: char| last.is_ascii_digit())
        && digits
            .chars()
            .all(|next| next.is_ascii_digit() || next == '.')
        && digits.matches('.').count() < 2
}

const NUMBER_TYPES: [&str; 20] = [
    "int",
    "integer",
    "tinyint",
    "smallint",
    "mediumint",
    "bigint",
    "int2",
    "int4",
    "int8",
    "serial",
    "bigserial",
    "numeric",
    "decimal",
    "real",
    "float",
    "float4",
    "float8",
    "double",
    "money",
    "number",
];

pub fn is_number(type_name: &str) -> bool {
    // The values of a MySQL enum stand in the brackets
    type_name
        .split('(')
        .next()
        .unwrap_or_default()
        .split(' ')
        .any(|word| NUMBER_TYPES.contains(&word))
}

// What the server sends for a value. A cast to text writes some types otherwise: it cuts the
// spaces of a char(n) and spells a boolean out. Named schema: a closer match could take the call
fn sent_text(name: &str) -> String {
    format!("pg_catalog.format('%s', {name})")
}

// The first characters or bytes of a column, in the form they reach us in
fn head_of(name: &str, count: usize, is_binary: bool, engine: Engine) -> String {
    match engine {
        Engine::Postgres if is_binary => format!("substring({name} from 1 for {count})"),
        Engine::Postgres => format!("pg_catalog.left({}, {count})", sent_text(name)),
        Engine::MySql if is_binary => format!("left({name}, {count})"),
        Engine::MySql => format!("left(convert({name} using utf8mb4), {count})"),
        Engine::Sqlite => format!("substr({name}, 1, {count})"),
    }
}

// None where the engine cannot compare what it shows
fn looks_same(column: &Column, cell: &Cell, engine: Engine) -> Option<String> {
    let name = quoted(&column.name, engine);
    let type_name = column
        .type_name
        .split(['(', ' '])
        .next()
        .unwrap_or_default();
    match cell {
        Cell::Null => Some(format!("{name} is null")),
        // substr stops at a zero byte
        Cell::CutText { head, .. } if engine == Engine::Sqlite => {
            Some(format!("instr({name}, {}) = 1", text_literal(head, engine)))
        }
        Cell::CutText { head, .. } => {
            let start = head_of(&name, head.chars().count(), false, engine);
            Some(format!("{start} = {}", text_literal(head, engine)))
        }
        Cell::Bytes { head, len, is_text } => {
            let is_shape = engine == Engine::MySql
                && !["bit", "binary", "varbinary"].contains(&type_name)
                && !type_name.ends_with("blob");
            if is_shape {
                None
            } else if head.len() == *len {
                Some(format!("{name} = {}", literal(cell, engine)?))
            } else if *is_text {
                // As for a cut text, for substr stops at a zero byte
                let start = broken_text_literal(whole_letters(head));
                Some(format!("instr({name}, {start}) = 1"))
            } else {
                let start = head_of(&name, head.len(), true, engine);
                Some(format!("{start} = {}", bytes_literal(head, engine)))
            }
        }
        Cell::Number(text) | Cell::Text(text) if engine == Engine::Postgres => {
            let same = format!("{} = {}", sent_text(&name), text_literal(text, engine));
            // format() writes a NULL as an empty text
            Some(if text.is_empty() {
                format!("{name} is not null and {same}")
            } else {
                same
            })
        }
        Cell::Number(_) | Cell::Text(_)
            if engine == Engine::MySql && ["json", "float", "double"].contains(&type_name) =>
        {
            None
        }
        Cell::Number(_) | Cell::Text(_) => Some(format!("{name} = {}", literal(cell, engine)?)),
    }
}

// The value and its length in bytes, NULL where all of it comes. More than one row means that
// nothing tells them apart. `columns` and `row` are what the server returned: the tree can be older.
// `hidden` holds the cells of `identity`
pub fn value_sql(
    table: &Table,
    engine: Engine,
    columns: &[Column],
    row: &[Cell],
    hidden: &[Cell],
    place: usize,
) -> Option<String> {
    let identity = identity(table, engine);
    let key = table.key();
    let types = key
        .iter()
        .map(|name| column_of(table, name).map_or("", |column| column.type_name.as_str()));
    let conditions: Vec<String> = if !identity.is_empty() {
        if hidden.len() != identity.len() {
            return None;
        }
        identity
            .iter()
            .zip(hidden)
            .zip(types.chain(std::iter::repeat("")))
            .map(|((name, cell), type_name)| {
                Some(format!("{name} = {}", sought(cell, type_name, engine)?))
            })
            .collect::<Option<_>>()?
    } else {
        columns
            .iter()
            .zip(row)
            .filter_map(|(column, cell)| looks_same(column, cell, engine))
            .collect()
    };
    if conditions.is_empty() {
        return None;
    }

    let name = quoted(&columns.get(place)?.name, engine);
    let is_binary = matches!(row.get(place)?, Cell::Bytes { .. });
    let head = head_of(&name, MAX_VALUE_BYTES, is_binary, engine);
    let value = match engine {
        // Its functions stop at a zero byte in a text, and nothing crosses a network here
        Engine::Sqlite => format!("{name}, null"),
        Engine::Postgres if !is_binary => {
            format!(
                "{head}, pg_catalog.octet_length(pg_catalog.convert_to({}, 'UTF8'))",
                sent_text(&name)
            )
        }
        Engine::MySql if !is_binary => {
            format!("{head}, octet_length(convert({name} using utf8mb4))")
        }
        Engine::Postgres => format!("{head}, pg_catalog.octet_length({name})"),
        Engine::MySql => format!("{head}, octet_length({name})"),
    };

    Some(format!(
        "select {value} from {}.{} where {} limit 2",
        quoted(&table.schema, engine),
        quoted(&table.name, engine),
        conditions.join(" and ")
    ))
}

fn column_of<'a>(table: &'a Table, name: &str) -> Option<&'a TableColumn> {
    let exact = table.columns.iter().find(|column| column.name == name);
    // SQLite keeps the case a foreign key was written in
    exact.or_else(|| {
        table
            .columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(name))
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Related {
    pub schema: String,
    pub table: String,
    pub filter: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Relations {
    pub targets: Vec<Related>,
    pub sources: Vec<Related>,
}

// A foreign key of a table, seen from its own rows
pub struct Link {
    is_target: bool,
    // The table the link is seen from
    own_name: String,
    schema: String,
    table: String,
    columns: Vec<LinkColumn>,
}

struct LinkColumn {
    ours: String,
    theirs: String,
    their_type: String,
    is_alike: bool,
    has_collation: bool,
}

#[derive(PartialEq)]
enum Affinity {
    Number,
    Text,
    None,
}

// The rules by which SQLite converts what a column of a declared type is given
fn affinity(type_name: &str) -> Affinity {
    let has = |part| type_name.contains(part);
    if has("int") {
        Affinity::Number
    } else if ["char", "clob", "text"].into_iter().any(has) {
        Affinity::Text
    } else if type_name.is_empty() || has("blob") {
        Affinity::None
    } else {
        Affinity::Number
    }
}

pub fn links(catalog: &Catalog, table: &Table, engine: Engine) -> Vec<Link> {
    let same_link = |one: &ForeignKey, other: &ForeignKey| {
        (&one.constraint, &one.schema, &one.table)
            == (&other.constraint, &other.schema, &other.table)
    };
    let is_here = |schema: &str, name: &str| {
        let is_named = match engine {
            Engine::Sqlite => name.eq_ignore_ascii_case(&table.name),
            Engine::Postgres | Engine::MySql => name == table.name,
        };
        is_named && schema == table.schema
    };
    let link = |parts: &[ForeignKey], is_target: bool| {
        let first = &parts[0];
        let other = if is_target {
            catalog.table(engine, &first.target_schema, &first.target_table)?
        } else {
            catalog.table(engine, &first.schema, &first.table)?
        };
        let columns = parts
            .iter()
            .map(|part| {
                let (ours, theirs) = if is_target {
                    (&part.column, &part.target_column)
                } else {
                    (&part.target_column, &part.column)
                };
                let ours = column_of(table, ours)?;
                let theirs = column_of(other, theirs)?;
                Some(LinkColumn {
                    ours: ours.name.clone(),
                    theirs: theirs.name.clone(),
                    their_type: theirs.type_name.clone(),
                    // What ANY does depends on whether its table is STRICT
                    is_alike: affinity(&ours.type_name) == affinity(&theirs.type_name)
                        && ours.type_name != "any"
                        && theirs.type_name != "any",
                    has_collation: part.has_collation,
                })
            })
            .collect::<Option<_>>()?;

        Some(Link {
            is_target,
            own_name: table.name.clone(),
            schema: other.schema.clone(),
            table: other.name.clone(),
            columns,
        })
    };

    let mut found = Vec::new();
    for parts in catalog.foreign_keys.chunk_by(same_link) {
        let first = &parts[0];
        if is_here(&first.schema, &first.table) {
            found.extend(link(parts, true));
        }
        if is_here(&first.target_schema, &first.target_table) {
            found.extend(link(parts, false));
        }
    }

    found
}

// SQLite compares a foreign key by the type and the collation of the column it points to. Where the
// two columns differ, that column has to stand in the comparison itself
fn is_compared_by_parent(link: &Link, cells: &[&Cell], engine: Engine) -> bool {
    engine == Engine::Sqlite
        && !link.is_target
        && link.columns.iter().zip(cells).any(|(column, cell)| {
            let is_text = matches!(cell, Cell::Text(_) | Cell::Bytes { is_text: true, .. });
            !column.is_alike || column.has_collation && is_text
        })
}

// The rows this one points to, and those that point here
pub fn relations<'a>(
    links: &[Link],
    engine: Engine,
    cell: impl Fn(&str) -> Option<&'a Cell>,
) -> Relations {
    let mut found = Relations::default();
    for link in links {
        let cells: Option<Vec<&Cell>> = link
            .columns
            .iter()
            .map(|column| cell(&column.ours))
            .collect();
        let Some(cells) = cells else {
            continue;
        };
        let values: Option<Vec<String>> = cells
            .iter()
            .zip(&link.columns)
            .map(|(cell, column)| sought(cell, &column.their_type, engine))
            .collect();
        let Some(values) = values else {
            continue;
        };

        let pairs = link.columns.iter().zip(values);
        let filter = if is_compared_by_parent(link, &cells, engine) {
            let alias = if link.table.eq_ignore_ascii_case("p") {
                "parent"
            } else {
                "p"
            };
            let child = quoted(&link.table, engine);
            let conditions: Vec<String> = pairs
                .map(|(column, value)| {
                    let ours = quoted(&column.ours, engine);
                    let theirs = quoted(&column.theirs, engine);
                    // The plus takes the type of the child's column away
                    format!("{alias}.{ours} = {value} and {alias}.{ours} = +{child}.{theirs}")
                })
                .collect();
            format!(
                "exists (select 1 from {} {alias} where {})",
                quoted(&link.own_name, engine),
                conditions.join(" and ")
            )
        } else {
            let conditions: Vec<String> = pairs
                .map(|(column, value)| format!("{} = {value}", quoted(&column.theirs, engine)))
                .collect();
            conditions.join(" and ")
        };
        let related = Related {
            schema: link.schema.clone(),
            table: link.table.clone(),
            filter,
        };
        if link.is_target {
            found.targets.push(related);
        } else {
            found.sources.push(related);
        }
    }

    found
}
