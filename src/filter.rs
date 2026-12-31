use std::ops::Range;

use crate::browse::{Field, Page, PageSql, unquoted};
use crate::catalog::{Catalog, Table, TableColumn};
use crate::completion::{Completions, Item, ItemKind, Query, at_caret, quoted, rank};
use crate::db::{DbError, Engine};
use crate::split::{Scan, Token};

// Names less alike than this are no typing mistake
const ALIKE: f64 = 0.8;

const BEFORE_VALUE: [&str; 14] = [
    "and", "or", "not", "like", "ilike", "between", "in", "case", "when", "then", "else",
    "distinct", "escape", "any",
];
const VALUES: [&str; 8] = [
    "not", "exists", "null", "true", "false", "case", "cast", "coalesce",
];

// Where the server found a mistake in what the user typed
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mistake {
    pub field: Field,
    pub range: Range<usize>,
    // The column that the wrong name is closest to
    pub column: Option<String>,
}

// Only a list the user asked for may cover a finished text: Enter would take its first line
pub fn complete_field(
    field: Field,
    text: &str,
    caret: usize,
    engine: Engine,
    table: &Table,
    catalog: &Catalog,
    is_asked: bool,
) -> Option<Completions> {
    let at = at_caret(text, caret, engine)?;
    let place = Place {
        query: &at.query,
        table,
    };
    let values = place.enum_column();
    if at.is_literal {
        values?;
    }

    let typed = text[at.replace.clone()].trim_start_matches(['"', '`', '[', '\'']);
    let (mut items, is_short) = match values {
        Some(column) => (enum_values(column, engine), true),
        None => place.items(field, engine, catalog),
    };
    let replace = at.replaced(caret, &items);
    if !is_asked {
        let is_whole = items
            .iter()
            .any(|item| item.insert.eq_ignore_ascii_case(&text[replace.clone()]));
        if is_whole || (replace.is_empty() && !is_short) {
            return None;
        }
    }
    rank(&mut items, typed);

    (!items.is_empty()).then_some(Completions { replace, items })
}

struct Place<'a> {
    query: &'a Query<'a>,
    table: &'a Table,
}

impl<'a> Place<'a> {
    // True marks a short list that may open by itself
    fn items(&self, field: Field, engine: Engine, catalog: &Catalog) -> (Vec<Item>, bool) {
        let query = self.query;
        let Some(last) = query.before.checked_sub(1) else {
            return (self.values(field, catalog), false);
        };
        if query.is_symbol(last, '.') {
            return (query.columns(self.table), true);
        }

        let word = query.word(last).to_ascii_lowercase();
        let before = last.checked_sub(1);
        let is_operand = before.is_some_and(|index| self.is_comparison(index));
        let follows_column = !is_operand && self.column(last).is_some();
        let words: &[&str] = match field {
            Field::Order => match word.as_str() {
                "asc" | "desc" if engine != Engine::MySql => &["nulls first", "nulls last"],
                "nulls" if engine != Engine::MySql => &["first", "last"],
                "asc" | "desc" | "nulls" => &[],
                "first" | "last" if before.is_some_and(|index| is_word(query, index, "nulls")) => {
                    &[]
                }
                _ if self.expects_value(last, &word) => {
                    return (self.values(field, catalog), false);
                }
                _ => match engine {
                    // The combinations that differ from what the engine does by itself
                    Engine::Postgres => &["asc", "desc", "asc nulls first", "desc nulls last"],
                    Engine::Sqlite => &["asc", "desc", "asc nulls last", "desc nulls first"],
                    Engine::MySql => &["asc", "desc"],
                },
            },
            Field::Filter => match word.as_str() {
                "is" => &["null", "not null"],
                "not" if before.is_some_and(|index| is_word(query, index, "is")) => &["null"],
                "not" if before.is_some_and(|index| self.column(index).is_some()) => {
                    &["in (", "like", "between"]
                }
                _ if follows_column => &[
                    "=",
                    "<>",
                    ">",
                    "<",
                    ">=",
                    "<=",
                    "in (",
                    "like",
                    "is null",
                    "is not null",
                    "between",
                    "not in (",
                    "not like",
                ],
                _ if self.expects_value(last, &word) => {
                    return (self.values(field, catalog), false);
                }
                _ => return (keywords(&["and", "or"]), false),
            },
        };
        let mut items = keywords(words);
        if field == Field::Filter && follows_column && engine == Engine::Postgres {
            items.extend(keywords(&["ilike", "not ilike"]));
        }

        (items, true)
    }

    fn values(&self, field: Field, catalog: &Catalog) -> Vec<Item> {
        let mut items = self.query.columns(self.table);
        items.extend(catalog.functions.iter().map(|function| {
            Item {
                label: function.name.clone(),
                detail: function.schema.clone(),
                insert: self
                    .query
                    .in_schema(&function.schema, &function.name, catalog),
                kind: ItemKind::Function,
            }
        }));
        if field == Field::Filter {
            items.extend(keywords(&VALUES));
        }

        items
    }

    fn expects_value(&self, last: usize, word: &str) -> bool {
        self.is_open(last) || BEFORE_VALUE.contains(&word)
    }

    // A symbol that something has to follow
    fn is_open(&self, index: usize) -> bool {
        self.query
            .symbol(index)
            .is_some_and(|symbol| symbol != ')' && symbol != ']')
    }

    fn is_comparison(&self, index: usize) -> bool {
        self.query
            .symbol(index)
            .is_some_and(|symbol| "=<>!".contains(symbol))
    }

    fn column(&self, index: usize) -> Option<&'a TableColumn> {
        let name = self.query.name(index)?;

        self.table
            .columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(&name))
    }

    // The enum column whose value stands at the caret
    fn enum_column(&self) -> Option<&'a TableColumn> {
        let query = self.query;
        let mut index = query.before.checked_sub(1)?;
        if self.is_comparison(index) {
            while self.is_comparison(index) {
                index = index.checked_sub(1)?;
            }
        } else {
            while query.is_symbol(index, ',') {
                index = index.checked_sub(2)?;
            }
            if !query.is_symbol(index, '(') || !is_word(query, index.checked_sub(1)?, "in") {
                return None;
            }
            index = index.checked_sub(2)?;
            if is_word(query, index, "not") {
                index = index.checked_sub(1)?;
            }
        }

        self.column(index)
            .filter(|column| !column.values.is_empty())
    }
}

fn is_word(query: &Query, index: usize, word: &str) -> bool {
    query.word(index).eq_ignore_ascii_case(word)
}

fn keywords(words: &[&str]) -> Vec<Item> {
    words
        .iter()
        .map(|word| Item {
            label: word.to_string(),
            detail: String::new(),
            insert: word.to_string(),
            kind: ItemKind::Keyword,
        })
        .collect()
}

fn enum_values(column: &TableColumn, engine: Engine) -> Vec<Item> {
    // MySQL writes every value into the name of the type
    let type_name = column.type_name.split('(').next().unwrap_or_default();

    column
        .values
        .iter()
        .map(|value| {
            let mut text = value.replace('\'', "''");
            if engine == Engine::MySql {
                text = text.replace('\\', "\\\\");
            }
            let literal = format!("'{text}'");
            Item {
                label: literal.clone(),
                detail: type_name.to_string(),
                insert: literal,
                kind: ItemKind::Value,
            }
        })
        .collect()
}

// SQLite takes a name in double quotes that is no column for a text and says nothing.
// `columns` are those of the rows on the screen: the tree can be older than the table
pub fn misread_name(
    sql: &PageSql,
    page: &Page,
    table: &Table,
    columns: &[String],
) -> Option<DbError> {
    // A search table has more columns than it tells
    if table.has_hidden_columns {
        return None;
    }
    let rowids: &[&str] = if table.has_rowid {
        &["rowid", "_rowid_", "oid"]
    } else {
        &[]
    };
    let known: Vec<&str> = table
        .columns
        .iter()
        .map(|column| column.name.as_str())
        .chain(columns.iter().map(String::as_str))
        .chain(rowids.iter().copied())
        .collect();

    [Field::Filter, Field::Order].into_iter().find_map(|field| {
        let text = page.text(field);
        let mut tokens = Vec::new();
        let mut scan = Scan::new(text, Engine::Sqlite);
        while let Some(token) = scan.next() {
            tokens.push((token, scan.start..scan.offset));
        }
        let is_word = |at: usize, words: &[&str]| {
            matches!(tokens.get(at), Some((Token::Word(word), _))
                if words.iter().any(|known| word.eq_ignore_ascii_case(known)))
        };
        let is_symbol = |at: usize, symbol| {
            matches!(tokens.get(at), Some((Token::Symbol(found), _)) if *found == symbol)
        };
        // cast(id as unsigned "big int")
        let is_type = |at: usize| {
            (0..at)
                .rev()
                .take_while(|at| matches!(tokens[*at].0, Token::Word(_) | Token::Name))
                .any(|at| is_word(at, &["as"]))
        };
        // The names of a subquery belong to other tables
        if (0..tokens.len()).any(|at| is_word(at, &["select"])) {
            return None;
        }

        let range = tokens.iter().enumerate().find_map(|(at, (_, range))| {
            let before = at.checked_sub(1);
            let is_other = is_symbol(at + 1, '.')
                || is_symbol(at + 1, '(')
                || before.is_some_and(|at| is_symbol(at, '.') || is_word(at, &["collate", "in"]))
                || is_type(at);
            let word = &text[range.clone()];
            let is_unknown = word.starts_with('"')
                && !known.iter().any(|name| name.eq_ignore_ascii_case(&unquoted(word)));
            (is_unknown && !is_other).then(|| range.clone())
        })?;
        let name = unquoted(&text[range.clone()]);

        Some(DbError {
            message: format!("no such column: {name}"),
            position: Some(sql.position(field, range.start)),
            ..DbError::default()
        })
    })
}

pub fn mistake(
    error: &DbError,
    sql: &PageSql,
    page: &Page,
    engine: Engine,
    table: &Table,
) -> Option<Mistake> {
    let is_unknown = match engine {
        Engine::Postgres => error.code.as_deref() == Some("42703"),
        Engine::MySql => error.code.as_deref() == Some("1054"),
        Engine::Sqlite => error.message.starts_with("no such column"),
    };
    let (field, range) = match error.position {
        Some(position) => {
            let (field, offset) = sql.field_at(position)?;
            (field, name_at(page.text(field), offset, engine))
        }
        // MySQL names the column and the clause, but not the place
        None if is_unknown => {
            let mut quotes = error.message.split('\'').skip(1).step_by(2);
            let name = quotes.next()?.rsplit('.').next()?;
            let is_order = quotes
                .next()
                .is_some_and(|clause| clause.to_ascii_lowercase().starts_with("order"));

            let mut found: Vec<(Field, Range<usize>)> = Vec::new();
            let mut has_subquery = false;
            for field in [Field::Filter, Field::Order] {
                let text = page.text(field);
                let mut scan = Scan::new(text, engine);
                while let Some(token) = scan.next() {
                    let range = scan.start..scan.offset;
                    let word = &text[range.clone()];
                    has_subquery |= word.eq_ignore_ascii_case("select");
                    let is_name = matches!(token, Token::Word(_) | Token::Name);
                    if is_name && unquoted(word).eq_ignore_ascii_case(name) {
                        found.push((field, range));
                    }
                }
            }
            // A subquery has clauses of its own, where the same name can be right
            if has_subquery && found.len() > 1 {
                return None;
            }

            let is_blamed = |(field, _): &(Field, _)| (*field == Field::Order) == is_order;
            let place = found.iter().position(is_blamed).unwrap_or_default();
            found.into_iter().nth(place)?
        }
        None => return None,
    };

    let name = unquoted(&page.text(field)[range.clone()]).to_lowercase();
    let column = is_unknown
        .then(|| {
            table
                .columns
                .iter()
                .map(|column| {
                    let alike = strsim::jaro_winkler(&name, &column.name.to_lowercase());
                    (alike, column)
                })
                .filter(|(alike, _)| *alike >= ALIKE)
                .max_by(|(one, _), (other, _)| one.total_cmp(other))
        })
        .flatten()
        .map(|(_, column)| column.name.clone());

    Some(Mistake {
        field,
        range,
        column,
    })
}

// PostgreSQL points at the first part of a.b, and b is the column
fn name_at(text: &str, offset: usize, engine: Engine) -> Range<usize> {
    let mut scan = Scan::new(text, engine);
    let mut found = 0..0;
    let mut is_joined = false;
    while let Some(token) = scan.next() {
        let is_dot = token == Token::Symbol('.');
        if scan.start > offset && !is_joined && !is_dot {
            break;
        }
        if !is_dot {
            found = scan.start..scan.offset;
        }
        is_joined = is_dot;
    }

    found
}

// The whole text and the caret behind the paste: only the text around it tells code from a string
pub fn pasted(text: &str, selected: Range<usize>, paste: &str, engine: Engine) -> (String, usize) {
    let after = &text[selected.end..];
    let line = one_line(&[&text[..selected.start], paste, after].concat(), engine);
    let caret = line.strip_suffix(after).unwrap_or(&line).len();

    (line, caret)
}

// Strings keep their line breaks: they are part of the value
fn one_line(text: &str, engine: Engine) -> String {
    let mut scan = Scan::new(text, engine);
    let mut tokens = Vec::new();
    while scan.next().is_some() {
        tokens.push((scan.start..scan.offset, true));
    }
    // On one line a -- comment would take the rest of the condition along
    let comments = scan.comments.into_iter().filter_map(|(range, _)| {
        let is_cut = !text[range.clone()].starts_with("/*") && range.end < text.len();
        is_cut.then_some((range, false))
    });
    let mut pieces: Vec<(Range<usize>, bool)> = tokens.into_iter().chain(comments).collect();
    pieces.sort_by_key(|(range, _)| range.start);

    let mut line = String::new();
    let mut end = 0;
    for (range, is_kept) in pieces {
        line.push_str(&text[end..range.start].replace(['\n', '\r'], " "));
        if is_kept {
            line.push_str(&text[range.clone()]);
        }
        end = range.end;
    }
    line.push_str(&text[end..].replace(['\n', '\r'], " "));

    line
}

impl Mistake {
    pub fn fixed(&self, page: &Page, engine: Engine) -> Option<String> {
        let mut text = page.text(self.field).to_string();
        text.replace_range(self.range.clone(), &quoted(self.column.as_ref()?, engine));

        Some(text)
    }
}
