use unidb::db::Engine::{self, MySql, Postgres, Sqlite};
use unidb::split::{statement_at, statements};

fn split(sql: &str, engine: Engine) -> Vec<&str> {
    statements(sql, engine)
        .into_iter()
        .map(|range| &sql[range])
        .collect()
}

// A semicolon inside a string, a name, a comment or a body does not end a statement.
// GIVEN texts in the dialect of each engine, each holding such a semicolon
// WHEN they are split
// THEN every statement comes out whole
#[test]
fn keeps_quoted_semicolons() {
    for (engine, sql, expected) in [
        (
            Postgres,
            "select 'a;b'; select 2",
            vec!["select 'a;b'", "select 2"],
        ),
        (
            Postgres,
            "select 'it''s;'; select 2",
            vec!["select 'it''s;'", "select 2"],
        ),
        (
            Postgres,
            r"select 'a\'; select 2",
            vec![r"select 'a\'", "select 2"],
        ),
        (
            Postgres,
            r"select e'a\';b'; select 2",
            vec![r"select e'a\';b'", "select 2"],
        ),
        (
            MySql,
            r"select 'a\';b'; select 2",
            vec![r"select 'a\';b'", "select 2"],
        ),
        (
            MySql,
            "select `a;b`; select 2",
            vec!["select `a;b`", "select 2"],
        ),
        (
            MySql,
            "select 1 # a;b\n; select 2",
            vec!["select 1 # a;b", "select 2"],
        ),
        (
            MySql,
            "select 2--1; select 2",
            vec!["select 2--1", "select 2"],
        ),
        (
            Sqlite,
            "select [a;b]; select 2",
            vec!["select [a;b]", "select 2"],
        ),
        (
            Postgres,
            "select 1 /* a; /* b; */ c; */; select 2",
            vec!["select 1 /* a; /* b; */ c; */", "select 2"],
        ),
        (
            Postgres,
            "do $x$ begin; $$ ; end $x$; select $1",
            vec!["do $x$ begin; $$ ; end $x$", "select $1"],
        ),
    ] {
        assert_eq!(split(sql, engine), expected, "{sql}");
    }
}

// A trigger or a routine is one statement, whatever blocks its body holds.
// GIVEN a routine whose body has CASE and IF blocks, followed by "select 2"
// WHEN the text is split
// THEN there are two statements, and the second is "select 2"
#[test]
fn keeps_a_routine_whole() {
    for (engine, routine) in [
        (
            Sqlite,
            "create trigger t after insert on a begin update a set b = case when 1 then 2 end; delete from c; end",
        ),
        (
            MySql,
            "create procedure p() begin if 1 then select 1; end if; case 1 when 1 then select 1; end case; end",
        ),
        (
            Postgres,
            "create function f() returns int begin atomic select 1; select case when true then 1 end; end",
        ),
    ] {
        let sql = format!("{routine}; select 2");
        assert_eq!(split(&sql, engine), [routine, "select 2"]);
    }
}

// A transaction typed by hand is separate statements.
#[test]
fn splits_a_transaction() {
    for engine in [Postgres, MySql, Sqlite] {
        assert_eq!(
            split("begin; select 1; end;", engine),
            ["begin", "select 1", "end"]
        );
    }
}

// Comments and empty statements are not run on their own.
// GIVEN "; -- note\n ;"
// WHEN it is split
// THEN there is nothing to run
#[test]
fn skips_what_has_no_code() {
    assert!(split("; -- note\n ;", Postgres).is_empty());
}

// Run takes the statement the caret is in, also right after its semicolon.
// GIVEN "select 1;\nselect 2;"
// WHEN the caret is at the start, after the first semicolon, in the second line and at the end
// THEN the first two give "select 1" and the last two give "select 2"
#[test]
fn finds_the_statement_at_the_caret() {
    let sql = "select 1;\nselect 2;";
    let at = |offset| statement_at(sql, offset, Postgres).map(|range| &sql[range]);

    assert_eq!(at(0), Some("select 1"));
    assert_eq!(at(9), Some("select 1"));
    assert_eq!(at(12), Some("select 2"));
    assert_eq!(at(sql.len()), Some("select 2"));
}

// Text that is still being typed never breaks the splitter.
#[test]
fn survives_unfinished_text() {
    for text in [
        "'", "\"é", "$", "$é$", "/*", "e'\\", "[", "`a", "$$a", "--", "é;'é",
    ] {
        for engine in [Postgres, MySql, Sqlite] {
            for range in statements(text, engine) {
                assert!(text.get(range).is_some(), "{text}");
            }
        }
    }
}
