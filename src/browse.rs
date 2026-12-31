use std::ops::Range;

use crate::catalog::{ObjectKind, Table};
use crate::completion::quoted;
use crate::db::Engine;
use crate::split::{Scan, Token};

const PAGE_ROWS: usize = 500;
const SORTED_CHARS: usize = 1_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub filter: String,
    pub order: String,
    pub number: usize,
    pub rows: usize,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            filter: String::new(),
            order: String::new(),
            number: 0,
            rows: PAGE_ROWS,
        }
    }
}

impl Page {
    pub fn first_row(&self) -> usize {
        self.number * self.rows
    }

    pub fn text(&self, field: Field) -> &str {
        match field {
            Field::Filter => &self.filter,
            Field::Order => &self.order,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Filter,
    Order,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "A bracket, a quote or a comment is not closed, a ; ends the text too early, or a /*! comment holds code"
)]
pub struct Unbalanced(pub Field);

#[derive(Debug, PartialEq, Eq)]
pub struct PageSql {
    pub text: String,
    filter: Range<usize>,
    order: Range<usize>,
}

impl PageSql {
    pub fn new(table: &Table, engine: Engine, page: &Page) -> Result<Self, Unbalanced> {
        let mut columns = columns(table, engine);
        columns.extend(identity(table, engine));
        let ties = ties(table, engine, &page.order);
        // One row more tells whether there is a next page
        let limit = format!("\nlimit {} offset {}", page.rows + 1, page.first_row());

        Self::build(table, engine, page, &columns, &ties, &limit)
    }

    // Every row the page is one part of
    pub fn all(table: &Table, engine: Engine, page: &Page) -> Result<Self, Unbalanced> {
        // Without a key the server would sort the whole table by every column
        let ties = if table.key().is_empty() {
            String::new()
        } else {
            ties(table, engine, &page.order)
        };

        Self::build(table, engine, page, &columns(table, engine), &ties, "")
    }

    fn build(
        table: &Table,
        engine: Engine,
        page: &Page,
        columns: &[String],
        ties: &str,
        limit: &str,
    ) -> Result<Self, Unbalanced> {
        for (text, field) in [(&page.filter, Field::Filter), (&page.order, Field::Order)] {
            if !is_balanced(text, engine) {
                return Err(Unbalanced(field));
            }
        }

        let mut text = format!(
            "select {} from {}.{}",
            columns.join(", "),
            quoted(&table.schema, engine),
            quoted(&table.name, engine)
        );
        let mut place = |before: &str, clause: &str, after: &str| {
            text.push_str(before);
            let start = text.len();
            text.push_str(clause);
            let range = start..text.len();
            text.push_str(after);
            range
        };

        // A line break ends a comment left at the end of the user's text
        let filter = if page.filter.trim().is_empty() {
            0..0
        } else {
            place("\nwhere (", &page.filter, "\n)")
        };
        let order = if !page.order.trim().is_empty() {
            let after = if ties.is_empty() { "\n" } else { "\n, " };
            place("\norder by ", &page.order, after)
        } else if !ties.is_empty() {
            place("\norder by ", "", "")
        } else {
            0..0
        };
        text.push_str(ties);
        text.push_str(limit);

        Ok(Self {
            text,
            filter,
            order,
        })
    }

    pub fn position(&self, field: Field, offset: usize) -> usize {
        match field {
            Field::Filter => self.filter.start + offset,
            Field::Order => self.order.start + offset,
        }
    }

    // Where a position in the whole statement falls in what the user typed
    pub fn field_at(&self, position: usize) -> Option<(Field, usize)> {
        [(Field::Filter, &self.filter), (Field::Order, &self.order)]
            .into_iter()
            .find(|(_, range)| !range.is_empty() && (range.start..=range.end).contains(&position))
            .map(|(field, range)| (field, position - range.start))
    }
}

fn columns(table: &Table, engine: Engine) -> Vec<String> {
    let invisible = table.columns.iter().filter(|column| column.is_invisible);

    ["*".to_string()]
        .into_iter()
        .chain(invisible.map(|column| quoted(&column.name, engine)))
        .collect()
}

// What finds a row again; a page reads it behind the columns
pub fn identity(table: &Table, engine: Engine) -> Vec<String> {
    if table.kind == ObjectKind::View {
        return Vec::new();
    }

    // A column can take the name
    let rowid = ["rowid", "_rowid_", "oid"].into_iter().find(|name| {
        !table
            .columns
            .iter()
            .any(|column| column.name.eq_ignore_ascii_case(name))
    });
    let key = table.key();
    match (engine, rowid) {
        (Engine::Sqlite, Some(rowid)) if table.has_rowid => vec![rowid.into()],
        // Two partitions can hold the same ctid
        (Engine::Postgres, _) if key.is_empty() => vec!["tableoid".into(), "ctid".into()],
        _ => key.into_iter().map(|name| quoted(name, engine)).collect(),
    }
}

// Without a full order a row could stand on two pages or on none
fn ties(table: &Table, engine: Engine, order: &str) -> String {
    let key = table.key();
    let names: Vec<String> = if !key.is_empty() {
        key.into_iter().map(|name| quoted(name, engine)).collect()
    } else if table.kind == ObjectKind::Table && identity(table, engine).is_empty() {
        table
            .columns
            .iter()
            .map(|column| {
                let name = quoted(&column.name, engine);
                let is_long = ["text", "blob", "json"]
                    .iter()
                    .any(|long| column.type_name.ends_with(long));
                // Longer values overflow the sort buffer, and the sort reads no further anyway
                if engine == Engine::MySql && is_long {
                    format!("left({name}, {SORTED_CHARS})")
                } else {
                    name
                }
            })
            .collect()
    } else {
        identity(table, engine)
    };
    // The direction of the last term lets an index on it serve the whole order
    let direction = if ends_descending(order, engine) {
        " desc"
    } else {
        ""
    };

    names
        .iter()
        .map(|name| format!("{name}{direction}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn ends_descending(order: &str, engine: Engine) -> bool {
    let mut scan = Scan::new(order, engine);
    let mut is_descending = false;
    while let Some(token) = scan.next() {
        match token {
            Token::Symbol(',') => is_descending = false,
            Token::Word(word) => is_descending |= word.eq_ignore_ascii_case("desc"),
            _ => {}
        }
    }

    is_descending
}

// The text sits between brackets of ours, and only the last one may close the first
fn is_balanced(text: &str, engine: Engine) -> bool {
    let wrapped = format!("({text}\n)");
    let mut scan = Scan::new(&wrapped, engine);
    let mut depth = 0_usize;
    while let Some(token) = scan.next() {
        match token {
            Token::Symbol('(') => depth += 1,
            Token::Symbol(')') => {
                depth -= 1;
                if depth == 0 {
                    return scan.offset == wrapped.len();
                }
            }
            Token::End => return false,
            // The server runs what stands inside, and the brackets there are not counted
            Token::Literal if wrapped[scan.start..].starts_with("/*") => return false,
            _ => {}
        }
    }

    false
}

// The order a click on a header asks for next: ascending, descending, then none
pub fn next_order(order: &str, column: &str, engine: Engine) -> String {
    let name = quoted(column, engine);
    match sorted(order, engine).as_slice() {
        [(only, false)] if *only == column => format!("{name} desc"),
        [(only, true)] if *only == column => String::new(),
        _ => name,
    }
}

// The plain columns an order names, with true for a descending one
pub fn sorted(order: &str, engine: Engine) -> Vec<(String, bool)> {
    let mut found = Vec::new();
    let mut scan = Scan::new(order, engine);
    let mut term: Vec<(Token, Range<usize>)> = Vec::new();
    loop {
        let token = scan.next();
        if !matches!(token, None | Some(Token::Symbol(','))) {
            term.extend(token.map(|token| (token, scan.start..scan.offset)));
            continue;
        }

        if let [(Token::Word(_) | Token::Name, name), rest @ ..] = term.as_slice() {
            let is_plain = rest
                .iter()
                .all(|(token, _)| matches!(token, Token::Word(word) if is_direction(word)));
            if is_plain {
                let is_descending = rest.iter().any(
                    |(token, _)| matches!(token, Token::Word(word) if word.eq_ignore_ascii_case("desc")),
                );
                found.push((unquoted(&order[name.clone()]), is_descending));
            }
        }
        if token.is_none() {
            return found;
        }
        term.clear();
    }
}

fn is_direction(word: &str) -> bool {
    ["asc", "desc", "nulls", "first", "last"]
        .iter()
        .any(|known| word.eq_ignore_ascii_case(known))
}

pub(crate) fn unquoted(name: &str) -> String {
    let Some(quote) = name.chars().next().filter(|first| "\"`[".contains(*first)) else {
        return name.to_string();
    };
    let quote = if quote == '[' { ']' } else { quote };
    let inner = &name[1..name.len() - usize::from(name.len() > 1 && name.ends_with(quote))];

    inner.replace(&format!("{quote}{quote}"), &quote.to_string())
}
