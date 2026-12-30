use std::ops::Range;

use crate::db::Engine;

const ROUTINES: [&str; 4] = ["trigger", "procedure", "function", "event"];

pub fn statements(sql: &str, engine: Engine) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut scan = Scan::new(sql, engine);
    let mut start = 0;
    let mut has_code = false;
    let mut words: Vec<&str> = Vec::new();
    let mut depth = 0_usize;

    while let Some(token) = scan.next() {
        match token {
            Token::End if depth == 0 => {
                if has_code {
                    found.push(trimmed(sql, start..scan.offset - 1));
                }
                start = scan.offset;
                has_code = false;
                words.clear();
            }
            Token::Word(word) => {
                has_code = true;
                depth = nested(depth, word, &words, engine);
                words.push(word);
            }
            Token::End | Token::Name | Token::Symbol(_) | Token::Literal => has_code = true,
        }
    }
    if has_code {
        found.push(trimmed(sql, start..sql.len()));
    }

    found
}

pub fn statement_at(sql: &str, offset: usize, engine: Engine) -> Option<Range<usize>> {
    let all = statements(sql, engine);
    let index = all
        .iter()
        .rposition(|statement| statement.start <= offset)
        .unwrap_or(0);

    all.into_iter().nth(index)
}

// A routine's body holds semicolons between its BEGIN and END
fn nested(depth: usize, word: &str, before: &[&str], engine: Engine) -> usize {
    let is = |word: &str, other: &str| word.eq_ignore_ascii_case(other);
    let previous = before.last().copied().unwrap_or_default();
    let after_end = is(previous, "end");
    let is_routine = before.first().is_some_and(|first| is(first, "create"))
        && before
            .iter()
            .any(|word| ROUTINES.iter().any(|routine| is(word, routine)));

    let resumes = after_end
        && ["if", "loop", "while", "repeat"]
            .iter()
            .any(|block| is(word, block));

    if depth == 0 {
        let opens = match engine {
            Engine::Postgres => is(word, "atomic") && is(previous, "begin"),
            Engine::MySql | Engine::Sqlite => is(word, "begin"),
        };
        return usize::from(is_routine && (opens || resumes));
    }

    if is(word, "end") {
        depth - 1
    } else if is(word, "begin") || (is(word, "case") && !after_end) || resumes {
        depth + 1
    } else {
        depth
    }
}

fn trimmed(sql: &str, range: Range<usize>) -> Range<usize> {
    let text = &sql[range.clone()];
    let start = range.start + (text.len() - text.trim_start().len());

    start..start + text.trim().len()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Token<'a> {
    Word(&'a str),
    Name,
    Symbol(char),
    Literal,
    End,
}

pub(crate) struct Scan<'a> {
    sql: &'a str,
    engine: Engine,
    pub start: usize,
    pub offset: usize,
    // The caret at the end of an open comment is still inside it
    pub comments: Vec<(Range<usize>, bool)>,
}

impl<'a> Scan<'a> {
    pub fn new(sql: &'a str, engine: Engine) -> Self {
        Self {
            sql,
            engine,
            start: 0,
            offset: 0,
            comments: Vec::new(),
        }
    }

    pub fn next(&mut self) -> Option<Token<'a>> {
        loop {
            let rest = &self.sql[self.offset..];
            let first = rest.chars().next()?;
            let start = self.offset;
            self.start = start;

            if first.is_whitespace() {
                self.offset += first.len_utf8();
                continue;
            }
            if self.starts_line_comment(rest) {
                self.offset += rest.find('\n').unwrap_or(rest.len());
                self.comments.push((start..self.offset, true));
                continue;
            }
            if rest.starts_with("/*") {
                let end = self.block_comment_end(rest);
                self.offset += end;
                // MySQL runs what stands inside /*! */, and MariaDB /*M! */ too
                let runs = rest.starts_with("/*!") || rest.starts_with("/*M!");
                if self.engine == Engine::MySql && runs {
                    return Some(Token::Literal);
                }
                let is_open = !rest[..end].ends_with("*/") || end < 4;
                self.comments.push((start..self.offset, is_open));
                continue;
            }
            if first == ';' {
                self.offset += 1;
                return Some(Token::End);
            }
            if first.is_alphabetic() || first == '_' {
                let end = rest
                    .find(|next: char| !(next.is_alphanumeric() || next == '_' || next == '$'))
                    .unwrap_or(rest.len());
                self.offset += end;
                let word = &self.sql[start..self.offset];

                let escaped = self.engine == Engine::Postgres && word.eq_ignore_ascii_case("e");
                if escaped && self.sql[self.offset..].starts_with('\'') {
                    self.offset += quoted_end(&self.sql[self.offset..], '\'', true);
                    return Some(Token::Literal);
                }
                return Some(Token::Word(word));
            }

            let (length, token) = match first {
                '\'' => {
                    let backslash = self.engine == Engine::MySql;
                    (quoted_end(rest, '\'', backslash), Token::Literal)
                }
                '"' if self.engine == Engine::MySql => {
                    (quoted_end(rest, '"', true), Token::Literal)
                }
                '"' => (quoted_end(rest, '"', false), Token::Name),
                '`' if self.engine != Engine::Postgres => {
                    (quoted_end(rest, '`', false), Token::Name)
                }
                '[' if self.engine == Engine::Sqlite => {
                    (rest.find(']').map_or(rest.len(), |at| at + 1), Token::Name)
                }
                '$' if self.engine == Engine::Postgres => (dollar_end(rest), Token::Literal),
                digit if digit.is_ascii_digit() => {
                    let end =
                        rest.find(|next: char| !(next.is_ascii_alphanumeric() || next == '.'));
                    (end.unwrap_or(rest.len()), Token::Literal)
                }
                other => (other.len_utf8(), Token::Symbol(other)),
            };
            self.offset += length;
            return Some(token);
        }
    }

    fn starts_line_comment(&self, rest: &str) -> bool {
        match self.engine {
            // MySQL reads "a--1" as arithmetic
            Engine::MySql => {
                rest.starts_with('#')
                    || rest.strip_prefix("--").is_some_and(|after| {
                        after.is_empty() || after.starts_with(|next: char| next.is_whitespace())
                    })
            }
            Engine::Postgres | Engine::Sqlite => rest.starts_with("--"),
        }
    }

    fn block_comment_end(&self, rest: &str) -> usize {
        let bytes = rest.as_bytes();
        let mut depth = 1;
        let mut index = 2;
        while index + 1 < bytes.len() {
            match &bytes[index..index + 2] {
                b"*/" => {
                    depth -= 1;
                    index += 2;
                    if depth == 0 {
                        return index;
                    }
                }
                b"/*" if self.engine == Engine::Postgres => {
                    depth += 1;
                    index += 2;
                }
                _ => index += 1,
            }
        }

        rest.len()
    }
}

fn quoted_end(text: &str, quote: char, backslash: bool) -> usize {
    let mut chars = text.char_indices().skip(1).peekable();
    while let Some((index, next)) = chars.next() {
        if next == '\\' && backslash {
            chars.next();
        } else if next == quote && chars.next_if(|(_, after)| *after == quote).is_none() {
            return index + quote.len_utf8();
        }
    }

    text.len()
}

fn dollar_end(text: &str) -> usize {
    let Some(tag_end) = text[1..].find('$').map(|at| at + 2) else {
        return 1;
    };
    let tag = &text[..tag_end];
    let name = &tag[1..tag_end - 1];
    let is_tag = name
        .chars()
        .all(|next| next.is_alphanumeric() || next == '_')
        && !name.starts_with(|next: char| next.is_ascii_digit());
    if !is_tag {
        return 1;
    }

    text[tag_end..]
        .find(tag)
        .map_or(text.len(), |at| tag_end + at + tag_end)
}
