use std::cmp::Reverse;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::LazyLock;

use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::catalog::{Catalog, ObjectKind, Table};
use crate::db::{DbError, Engine};
use crate::split::{Scan, Token};

const MAX_ITEMS: usize = 200;
// How alike a table's name must be to be offered for an unknown one, from 0 to 1
const ALIKE_NAME: f64 = 0.6;

// Words that can follow a table and are not its alias, and that need quotes as a name
// What PostgreSQL 18 and MySQL 9 list as reserved, and what SQLite and MariaDB 11.8 refuse as a bare name
static NEEDS_QUOTES: LazyLock<HashSet<&str>> =
    LazyLock::new(|| include_str!("reserved.txt").lines().collect());

const RESERVED: [&str; 46] = [
    "and",
    "as",
    "asc",
    "between",
    "by",
    "case",
    "create",
    "cross",
    "default",
    "delete",
    "desc",
    "distinct",
    "else",
    "end",
    "except",
    "exists",
    "fetch",
    "for",
    "from",
    "full",
    "group",
    "having",
    "in",
    "inner",
    "insert",
    "intersect",
    "into",
    "is",
    "join",
    "left",
    "limit",
    "natural",
    "not",
    "null",
    "offset",
    "on",
    "or",
    "order",
    "right",
    "select",
    "set",
    "table",
    "union",
    "using",
    "values",
    "where",
];

const KEYWORDS: [&str; 64] = [
    "select",
    "from",
    "where",
    "join",
    "left join",
    "inner join",
    "on",
    "and",
    "or",
    "not",
    "in",
    "is null",
    "is not null",
    "exists",
    "between",
    "like",
    "group by",
    "order by",
    "having",
    "limit",
    "offset",
    "as",
    "distinct",
    "union",
    "union all",
    "except",
    "intersect",
    "with",
    "case",
    "when",
    "then",
    "else",
    "end",
    "insert into",
    "values",
    "update",
    "set",
    "delete from",
    "returning",
    "create table",
    "create index",
    "create view",
    "alter table",
    "drop table",
    "explain",
    "begin",
    "commit",
    "rollback",
    "asc",
    "desc",
    "null",
    "true",
    "false",
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "coalesce",
    "cast",
    "using",
    "references",
    "primary key",
    "default",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemKind {
    Key,
    Column,
    Table,
    View,
    Schema,
    Alias,
    Function,
    Condition,
    Keyword,
    Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub label: String,
    pub detail: String,
    pub insert: String,
    pub kind: ItemKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completions {
    pub replace: Range<usize>,
    pub items: Vec<Item>,
}

pub(crate) struct Placed<'a> {
    token: Token<'a>,
    range: Range<usize>,
}

#[derive(Clone, Debug)]
struct Relation {
    scope: usize,
    schema: Option<String>,
    name: String,
    alias: Option<String>,
    // The tokens of the written name, its schema included
    written: Range<usize>,
}

impl Relation {
    fn shown(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }
}

pub(crate) struct Query<'a> {
    sql: &'a str,
    engine: Engine,
    tokens: Vec<Placed<'a>>,
    // How many of the tokens stand before the caret
    pub before: usize,
}

pub(crate) struct Caret<'a> {
    pub query: Query<'a>,
    pub replace: Range<usize>,
    pub is_literal: bool,
    // The closed quotes around the caret
    pub quote: Option<Range<usize>>,
}

impl Caret<'_> {
    // An open quote ends at the next one, so text between the two may be no part of it
    pub fn replaced(&self, caret: usize, items: &[Item]) -> Range<usize> {
        let sql = self.query.sql;
        let is_whole = |quote: &&Range<usize>| {
            let rest = sql[caret..quote.end].strip_suffix(['\'', '"', '`', ']']);
            let is_word = rest.is_some_and(|rest| {
                rest.chars()
                    .all(|next| next.is_alphanumeric() || next == '_')
            });

            is_word
                || items
                    .iter()
                    .any(|item| item.insert == sql[(*quote).clone()])
        };

        self.quote
            .as_ref()
            .filter(is_whole)
            .unwrap_or(&self.replace)
            .clone()
    }
}

pub fn complete(sql: &str, caret: usize, engine: Engine, catalog: &Catalog) -> Option<Completions> {
    let at = at_caret(sql, caret, engine)?;
    if at.is_literal {
        return None;
    }

    let typed = sql[at.replace.clone()].trim_start_matches(['"', '`', '[']);
    let mut items = at.query.items(catalog);
    let replace = at.replaced(caret, &items);
    rank(&mut items, typed);

    (!items.is_empty()).then_some(Completions { replace, items })
}

// None inside a comment
pub(crate) fn at_caret(sql: &str, caret: usize, engine: Engine) -> Option<Caret<'_>> {
    let mut scan = Scan::new(sql, engine);
    let mut tokens: Vec<Placed> = Vec::new();
    let mut prefix = None;
    let mut is_literal = false;
    let mut quote = None;
    let mut before = 0;
    while let Some(token) = scan.next() {
        let range = scan.start..scan.offset;
        if token == Token::End {
            if range.start >= caret {
                break;
            }
            tokens.clear();
            before = 0;
            continue;
        }

        if range.start < caret && caret <= range.end {
            match token {
                Token::Word(_) => {
                    prefix = Some(range.start..caret);
                    continue;
                }
                Token::Name if caret < range.end || !is_closed(&sql[range.clone()]) => {
                    prefix = Some(range.start..caret);
                    quote = Some(range).filter(|range| is_closed(&sql[range.clone()]));
                    continue;
                }
                Token::Literal if caret < range.end || is_open_string(&sql[range.clone()]) => {
                    prefix = Some(range.start..caret);
                    is_literal = true;
                    quote = Some(range).filter(|range| !is_open_string(&sql[range.clone()]));
                    continue;
                }
                _ => {}
            }
        }
        if range.start < caret {
            before = tokens.len() + 1;
        }
        tokens.push(Placed { token, range });
    }
    let in_comment = scan.comments.iter().any(|(range, is_open)| {
        range.start < caret && (caret < range.end || (caret == range.end && *is_open))
    });
    if in_comment {
        return None;
    }

    Some(Caret {
        query: Query {
            sql,
            engine,
            tokens,
            before,
        },
        replace: prefix.unwrap_or(caret..caret),
        is_literal,
        quote,
    })
}

// A name in a statement that the server does not know, and what to write in its place
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableFix {
    pub range: Range<usize>,
    pub insert: String,
}

pub fn table_fix(
    sql: &str,
    error: &DbError,
    engine: Engine,
    catalog: &Catalog,
    current_schema: &str,
) -> Option<TableFix> {
    // PostgreSQL points at the name, the other two only quote it in the message
    let named = match (engine, error.code.as_deref()?) {
        (Engine::Postgres, "42P01") => None,
        (Engine::MySql, "1146") => Some(error.message.split('\'').nth(1)?),
        (Engine::Sqlite, _) => Some(error.message.strip_prefix("no such table: ")?),
        _ => return None,
    };
    let query = at_caret(sql, 0, engine)?.query;
    let range_of = |tokens: Range<usize>| {
        let first = query.tokens.get(tokens.start)?;
        let last = query.tokens.get(tokens.end.checked_sub(1)?)?;
        Some(first.range.start..last.range.end)
    };
    let position = match named {
        Some(named) => query.sole_mention(named, engine, current_schema)?,
        None => error.position?,
    };
    let relation = query.relations().0.into_iter().find(|relation| {
        range_of(relation.written.clone()).is_some_and(|range| range.contains(&position))
    })?;

    let typed = relation.name.to_lowercase();
    let schema = relation.schema.as_deref();
    let (_, _, table) = catalog
        .tables
        .iter()
        .filter(|table| schema.is_none_or(|schema| table.schema.eq_ignore_ascii_case(schema)))
        // A schema read before the table was dropped still lists it
        .filter(|table| {
            table.name != relation.name || schema.is_none() && table.schema != current_schema
        })
        .map(|table| {
            let alike = strsim::normalized_damerau_levenshtein(&typed, &table.name.to_lowercase());
            (alike, table.schema == current_schema, table)
        })
        .filter(|(alike, ..)| *alike >= ALIKE_NAME)
        .max_by(|(one, one_is_near, _), (other, other_is_near, _)| {
            one.total_cmp(other).then(one_is_near.cmp(other_is_near))
        })?;

    // A written schema stays as it is, so only the name behind it changes
    let (range, insert) = if schema.is_some() {
        let last = relation.written.end.checked_sub(1)?..relation.written.end;
        (range_of(last)?, quoted(&table.name, engine))
    } else if table.schema == current_schema {
        (range_of(relation.written)?, quoted(&table.name, engine))
    } else {
        let insert = format!(
            "{}.{}",
            quoted(&table.schema, engine),
            quoted(&table.name, engine)
        );
        (range_of(relation.written)?, insert)
    };

    Some(TableFix { range, insert })
}

pub fn quoted(name: &str, engine: Engine) -> String {
    let is_plain = match engine {
        // PostgreSQL folds a bare name to lower case
        Engine::Postgres => name
            .chars()
            .all(|next| next.is_ascii_lowercase() || next.is_ascii_digit() || next == '_'),
        Engine::MySql | Engine::Sqlite => name
            .chars()
            .all(|next| next.is_ascii_alphanumeric() || next == '_'),
    } && !name.starts_with(|first: char| first.is_ascii_digit())
        && !name.is_empty()
        && !NEEDS_QUOTES.contains(name.to_ascii_lowercase().as_str());
    if is_plain {
        return name.to_string();
    }

    match engine {
        Engine::MySql => format!("`{}`", name.replace('`', "``")),
        Engine::Postgres | Engine::Sqlite => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

impl Query<'_> {
    fn items(&self, catalog: &Catalog) -> Vec<Item> {
        let qualifier = self.qualifier();
        let (relations, visible) = self.relations();
        let shown: Vec<&Relation> = visible.iter().map(|index| &relations[*index]).collect();

        if !qualifier.is_empty() {
            return self.qualified(&qualifier, &shown, catalog);
        }
        if self.expects_relation() {
            return self.tables(&shown, catalog);
        }

        let mut items = Vec::new();
        if self.last_word().eq_ignore_ascii_case("on") {
            items.extend(self.conditions(&shown, catalog));
        }
        for relation in &shown {
            if let Some(table) = find_table(relation, catalog) {
                items.extend(self.columns(table));
            }
        }
        items.extend(shown.iter().map(|relation| {
            Item {
                label: relation.shown().to_string(),
                detail: relation
                    .alias
                    .as_ref()
                    .map_or_else(String::new, |_| relation.name.clone()),
                insert: quoted(relation.shown(), self.engine),
                kind: ItemKind::Alias,
            }
        }));
        items.extend(catalog.functions.iter().map(|function| Item {
            label: function.name.clone(),
            detail: function.schema.clone(),
            insert: self.in_schema(&function.schema, &function.name, catalog),
            kind: ItemKind::Function,
        }));
        items.extend(KEYWORDS.iter().map(|keyword| Item {
            label: keyword.to_string(),
            detail: String::new(),
            insert: keyword.to_string(),
            kind: ItemKind::Keyword,
        }));

        items
    }

    fn qualified(&self, qualifier: &[String], shown: &[&Relation], catalog: &Catalog) -> Vec<Item> {
        if let [name] = qualifier {
            // The innermost query comes last and hides an outer alias of the same name
            let relation = shown
                .iter()
                .rev()
                .find(|relation| relation.shown().eq_ignore_ascii_case(name));
            if let Some(relation) = relation {
                return find_table(relation, catalog)
                    .map(|table| self.columns(table))
                    .unwrap_or_default();
            }

            return catalog
                .tables
                .iter()
                .filter(|table| table.schema.eq_ignore_ascii_case(name))
                .map(|table| self.table(table, quoted(&table.name, self.engine)))
                .collect();
        }

        let [.., schema, name] = qualifier else {
            return Vec::new();
        };
        catalog
            .tables
            .iter()
            .find(|table| {
                table.schema.eq_ignore_ascii_case(schema) && table.name.eq_ignore_ascii_case(name)
            })
            .map(|table| self.columns(table))
            .unwrap_or_default()
    }

    fn tables(&self, shown: &[&Relation], catalog: &Catalog) -> Vec<Item> {
        let joined: Vec<&Table> = shown
            .iter()
            .filter_map(|relation| find_table(relation, catalog))
            .collect();
        let is_linked = |table: &Table| {
            catalog.foreign_keys.iter().any(|key| {
                let from = |table: &Table| table.schema == key.schema && table.name == key.table;
                let to = |table: &Table| {
                    table.schema == key.target_schema && table.name == key.target_table
                };
                joined
                    .iter()
                    .any(|other| (from(table) && to(other)) || (to(table) && from(other)))
            })
        };

        let mut tables: Vec<&Table> = catalog.tables.iter().collect();
        tables.sort_by_key(|table| (!is_linked(table), table.schema != catalog.current_schema));
        let mut items: Vec<Item> = self
            .cte_names()
            .into_iter()
            .map(|name| Item {
                insert: quoted(&name, self.engine),
                label: name,
                detail: "with".to_string(),
                kind: ItemKind::Alias,
            })
            .collect();
        items.extend(tables.into_iter().map(|table| {
            let insert = self.in_schema(&table.schema, &table.name, catalog);
            self.table(table, insert)
        }));

        let mut schemas: Vec<&str> = catalog
            .tables
            .iter()
            .map(|table| table.schema.as_str())
            .collect();
        schemas.dedup();
        items.extend(schemas.into_iter().map(|schema| Item {
            label: schema.to_string(),
            detail: "schema".to_string(),
            insert: quoted(schema, self.engine),
            kind: ItemKind::Schema,
        }));

        items
    }

    fn conditions(&self, shown: &[&Relation], catalog: &Catalog) -> Vec<Item> {
        let Some((joined, others)) = shown.split_last() else {
            return Vec::new();
        };
        let column = |relation: &Relation, name: &str| {
            let relation = quoted(relation.shown(), self.engine);
            format!("{relation}.{}", quoted(name, self.engine))
        };
        let matches = |relation: &Relation, schema: &str, name: &str| {
            find_table(relation, catalog)
                .is_some_and(|table| table.schema == schema && table.name == name)
        };

        let mut items = Vec::new();
        for key in &catalog.foreign_keys {
            for other in others {
                for (from, to) in [(*joined, *other), (*other, *joined)] {
                    if !matches(from, &key.schema, &key.table)
                        || !matches(to, &key.target_schema, &key.target_table)
                    {
                        continue;
                    }
                    let text = format!(
                        "{} = {}",
                        column(from, &key.column),
                        column(to, &key.target_column)
                    );
                    items.push(Item {
                        label: text.clone(),
                        detail: String::new(),
                        insert: text,
                        kind: ItemKind::Condition,
                    });
                }
            }
        }

        items
    }

    pub fn columns(&self, table: &Table) -> Vec<Item> {
        table
            .columns
            .iter()
            .map(|column| Item {
                label: column.name.clone(),
                detail: column.type_name.clone(),
                insert: quoted(&column.name, self.engine),
                kind: if column.key_place.is_some() {
                    ItemKind::Key
                } else {
                    ItemKind::Column
                },
            })
            .collect()
    }

    fn table(&self, table: &Table, insert: String) -> Item {
        Item {
            label: table.name.clone(),
            detail: table.schema.clone(),
            insert,
            kind: match table.kind {
                ObjectKind::Table => ItemKind::Table,
                ObjectKind::View => ItemKind::View,
            },
        }
    }

    pub fn in_schema(&self, schema: &str, name: &str, catalog: &Catalog) -> String {
        let name = quoted(name, self.engine);
        if schema == catalog.current_schema {
            name
        } else {
            format!("{}.{name}", quoted(schema, self.engine))
        }
    }

    pub fn name(&self, index: usize) -> Option<String> {
        let placed = self.tokens.get(index)?;
        match placed.token {
            Token::Word(word) => Some(word.to_string()),
            Token::Name => {
                let text = &self.sql[placed.range.clone()];
                let quote = text.chars().next()?;
                let close = if quote == '[' { ']' } else { quote };
                let inner = text[1..].strip_suffix(close).unwrap_or(&text[1..]);
                Some(inner.replace(&format!("{close}{close}"), &close.to_string()))
            }
            Token::Symbol(_) | Token::Literal | Token::End => None,
        }
    }

    pub fn is_symbol(&self, index: usize, symbol: char) -> bool {
        self.tokens
            .get(index)
            .is_some_and(|placed| placed.token == Token::Symbol(symbol))
    }

    pub fn symbol(&self, index: usize) -> Option<char> {
        match self.tokens.get(index)?.token {
            Token::Symbol(symbol) => Some(symbol),
            _ => None,
        }
    }

    pub fn word(&self, index: usize) -> &str {
        match self.tokens.get(index).map(|placed| placed.token) {
            Some(Token::Word(word)) => word,
            _ => "",
        }
    }

    fn last_word(&self) -> &str {
        self.before
            .checked_sub(1)
            .map_or("", |last| self.word(last))
    }

    fn qualifier(&self) -> Vec<String> {
        let mut names = Vec::new();
        let mut end = self.before;
        while end >= 2 && self.is_symbol(end - 1, '.') {
            let Some(name) = self.name(end - 2) else {
                break;
            };
            names.insert(0, name);
            end -= 2;
        }

        names
    }

    fn expects_relation(&self) -> bool {
        let Some(last) = self.before.checked_sub(1) else {
            return false;
        };
        if opens_relation(self.word(last)) {
            return true;
        }
        if !self.is_symbol(last, ',') {
            return false;
        }

        // A comma continues a FROM list unless another clause or an open bracket comes first
        let mut depth = 0;
        for index in (0..last).rev() {
            if self.is_symbol(index, ')') {
                depth += 1;
            } else if self.is_symbol(index, '(') {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            } else if depth == 0 {
                let word = self.word(index);
                if word.eq_ignore_ascii_case("from") {
                    return true;
                }
                if is_reserved(word) && !is_join_word(word) {
                    return false;
                }
            }
        }

        false
    }

    // Where the statement writes the name the server missed, if it does so in one place only.
    // Every token is counted: the list of relations does not know every shape of SQL
    fn sole_mention(&self, named: &str, engine: Engine, current_schema: &str) -> Option<usize> {
        let is = |index: usize, name: &str| {
            self.name(index)
                .is_some_and(|written| written.eq_ignore_ascii_case(name))
        };
        let tokens = 0..self.tokens.len();
        let bare = |name: &str| {
            let found = tokens.clone().filter(|index| is(*index, name));
            found.collect::<Vec<_>>()
        };
        let qualified = |schema: &str, name: &str| {
            let found = tokens.clone().filter(|index| {
                is(*index, name)
                    && *index >= 2
                    && self.is_symbol(index - 1, '.')
                    && is(index - 2, schema)
            });
            found.collect::<Vec<_>>()
        };

        let found = match (engine, named.split_once('.')) {
            // MySQL names the database even where the statement did not
            (Engine::MySql, Some((schema, name)))
                if schema.eq_ignore_ascii_case(current_schema) =>
            {
                bare(name)
            }
            (Engine::MySql, Some((schema, name))) => qualified(schema, name),
            // SQLite repeats what was written, and a quoted name can hold a dot itself
            (_, Some((schema, name))) => [bare(named), qualified(schema, name)].concat(),
            (_, None) => bare(named),
        };
        let [index] = found[..] else {
            return None;
        };

        self.tokens.get(index).map(|placed| placed.range.start)
    }

    // Every relation of the statement, and the ones a name at the caret can refer to
    fn relations(&self) -> (Vec<Relation>, Vec<usize>) {
        let mut found: Vec<Relation> = Vec::new();
        let mut scopes = vec![0];
        let mut in_from = vec![false];
        let mut next_scope = 1;
        let mut at_caret = scopes.clone();
        let mut index = 0;
        while index < self.tokens.len() {
            if index <= self.before {
                at_caret.clone_from(&scopes);
            }

            let word = self.word(index);
            let continues = self.is_symbol(index, ',') && in_from.last() == Some(&true);
            if self.is_symbol(index, '(') {
                scopes.push(next_scope);
                in_from.push(false);
                next_scope += 1;
            } else if self.is_symbol(index, ')') {
                if scopes.len() > 1 {
                    scopes.pop();
                    in_from.pop();
                }
            } else if opens_relation(word) || continues {
                if let Some(in_from) = in_from.last_mut() {
                    *in_from = continues || word.eq_ignore_ascii_case("from") || *in_from;
                }
                let scope = scopes.last().copied().unwrap_or_default();
                if let Some((relation, end)) = self.relation(index + 1, scope) {
                    found.push(relation);
                    // The caret may stand inside what was just read
                    if index < self.before {
                        at_caret.clone_from(&scopes);
                    }
                    index = end;
                    continue;
                }
            } else if is_reserved(word)
                && !is_join_word(word)
                && let Some(in_from) = in_from.last_mut()
            {
                *in_from = false;
            }
            index += 1;
        }
        if self.before >= self.tokens.len() {
            at_caret = scopes;
        }

        let mut visible: Vec<usize> = (0..found.len())
            .filter(|index| at_caret.contains(&found[*index].scope))
            .collect();
        visible.sort_by_key(|index| found[*index].scope);

        (found, visible)
    }

    fn relation(&self, mut index: usize, scope: usize) -> Option<(Relation, usize)> {
        while ["only", "lateral"]
            .iter()
            .any(|word| self.word(index).eq_ignore_ascii_case(word))
        {
            index += 1;
        }
        let is_name = |index: usize| self.name(index).filter(|_| !is_reserved(self.word(index)));

        let first = index;
        let mut name = is_name(index)?;
        let mut schema = None;
        index += 1;
        // "from audit." with the caret behind the dot names a schema so far
        if self.is_symbol(index, '.') && index + 1 == self.before {
            return None;
        }
        while self.is_symbol(index, '.') {
            let Some(next) = is_name(index + 1) else {
                break;
            };
            schema = Some(std::mem::replace(&mut name, next));
            index += 2;
        }
        let written = first..index;
        if self.word(index).eq_ignore_ascii_case("as") {
            index += 1;
        }
        let alias = is_name(index);
        if alias.is_some() {
            index += 1;
        }

        Some((
            Relation {
                scope,
                schema,
                name,
                alias,
                written,
            },
            index,
        ))
    }

    fn cte_names(&self) -> Vec<String> {
        if !self.word(0).eq_ignore_ascii_case("with") {
            return Vec::new();
        }

        (1..self.before)
            .filter(|index| {
                let opens = self.is_symbol(index + 2, '(')
                    || ["materialized", "not"]
                        .iter()
                        .any(|word| self.word(index + 2).eq_ignore_ascii_case(word));
                self.word(index + 1).eq_ignore_ascii_case("as") && opens
            })
            .filter_map(|index| self.name(index))
            .collect()
    }
}

fn find_table<'a>(relation: &Relation, catalog: &'a Catalog) -> Option<&'a Table> {
    let named = |table: &&Table| table.name.eq_ignore_ascii_case(&relation.name);
    match &relation.schema {
        Some(schema) => catalog
            .tables
            .iter()
            .filter(named)
            .find(|table| table.schema.eq_ignore_ascii_case(schema)),
        None => catalog
            .tables
            .iter()
            .filter(named)
            .max_by_key(|table| table.schema == catalog.current_schema),
    }
}

fn opens_relation(word: &str) -> bool {
    ["from", "join", "update", "into", "table"]
        .iter()
        .any(|opener| word.eq_ignore_ascii_case(opener))
}

fn is_join_word(word: &str) -> bool {
    [
        "join", "left", "right", "inner", "full", "cross", "natural", "on", "as", "and", "using",
    ]
    .iter()
    .any(|join| word.eq_ignore_ascii_case(join))
}

fn is_reserved(word: &str) -> bool {
    RESERVED
        .iter()
        .any(|reserved| word.eq_ignore_ascii_case(reserved))
}

fn is_closed(name: &str) -> bool {
    let close = if name.starts_with('[') {
        ']'
    } else {
        name.chars().next().unwrap_or(']')
    };

    name.len() > 1 && name.ends_with(close)
}

fn is_open_string(literal: &str) -> bool {
    let is_string = literal.starts_with(['\'', '"', '$', 'e', 'E']);

    is_string && (literal.len() < 2 || !literal.ends_with(['\'', '"', '$']))
}

// None for a name that does not match; an empty query matches every name
pub fn fuzzy(typed: &str) -> impl FnMut(&str) -> Option<u32> {
    let (pattern, mut matcher) = matcher(typed);
    let mut buffer = Vec::new();

    move |name| pattern.score(Utf32Str::new(name, &mut buffer), &mut matcher)
}

// Byte ranges of the letters that matched
pub fn matched(typed: &str, name: &str) -> Vec<Range<usize>> {
    let (pattern, mut matcher) = matcher(typed);
    let mut places = Vec::new();
    let score = pattern.indices(
        Utf32Str::new(name, &mut Vec::new()),
        &mut matcher,
        &mut places,
    );
    // With several words the first ones leave their places even when the last does not match
    if score.is_none() {
        return Vec::new();
    }
    places.sort_unstable();
    places.dedup();

    let letters: Vec<(usize, char)> = name.char_indices().collect();
    places
        .into_iter()
        .filter_map(|place| letters.get(place as usize))
        .map(|(start, letter)| *start..start + letter.len_utf8())
        .collect()
}

fn matcher(typed: &str) -> (Pattern, Matcher) {
    let mut config = Config::DEFAULT;
    config.prefer_prefix = true;
    let pattern = Pattern::new(
        typed,
        CaseMatching::Ignore,
        Normalization::Smart,
        AtomKind::Fuzzy,
    );

    (pattern, Matcher::new(config))
}

fn starts_with(name: &str, typed: &str) -> bool {
    name.get(..typed.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(typed))
}

pub(crate) fn rank(items: &mut Vec<Item>, typed: &str) {
    let mut score = fuzzy(typed);
    let mut scored: Vec<(u32, Item)> = items
        .drain(..)
        .filter(|item| item.kind != ItemKind::Keyword || starts_with(&item.label, typed))
        .filter_map(|item| score(&item.label).map(|score| (score, item)))
        .collect();
    scored.sort_by_key(|(score, item)| {
        let length = if typed.is_empty() {
            0
        } else {
            item.label.len()
        };
        (Reverse(*score), length)
    });

    let mut seen = HashSet::new();
    items.extend(
        scored
            .into_iter()
            .map(|(_, item)| item)
            .filter(|item| seen.insert((item.insert.clone(), item.detail.clone())))
            .take(MAX_ITEMS),
    );
}
