//! The splitter's cap on the dotted names one statement may have ([`NAMES`], public in
//! `dbee_sql::splitter`, 65,536): a statement with more is refused with
//! [`SplitError::TooManyNames`].

use dbee_sql::Dialect;
use dbee_sql::splitter::{NAMES, Piece, SplitError, Splitter};

/// What the splitter makes of a `SELECT` of `n` times `name`, given whole: the statement, or why
/// it is refused. More words follow the last name, so it is not the statement's last token.
fn outcome(d: Dialect, n: usize, name: &str) -> Result<&'static str, SplitError> {
    let sql = format!("SELECT {} FROM t WHERE x = 1;\n", vec![name; n].join(", "));
    let mut s = Splitter::new(d);
    s.push(sql.as_bytes())?;
    s.finish();
    match s.next_piece()? {
        Some(Piece::Statement(_)) => Ok("statement"),
        _ => Ok("another piece"),
    }
}

/// Names with quoted parts, as `d` quotes a name.
fn quoted(d: Dialect) -> [&'static str; 2] {
    match d {
        Dialect::Postgres => [r#""a"."b c""#, r#""a".b"#],
        Dialect::MySql => ["`a`.`b c`", "`a`.b"],
        Dialect::Sqlite => [r#"[a]."b c""#, "[a].b"],
    }
}

/// A statement with exactly [`NAMES`] dotted names is split; with one more it is refused, at the
/// line it starts on. A dotted name is one of two parts or more, quoted or not, and counts once
/// whatever its number of parts; a lone word (`x`) is not one.
#[test]
fn one_dotted_name_more_than_the_cap_is_refused_in_each_dialect() {
    for d in Dialect::ALL {
        for name in ["a.b", "a.b.c", "x, a.b"].into_iter().chain(quoted(d)) {
            assert_eq!(outcome(d, NAMES, name), Ok("statement"), "{d:?}: {NAMES} times {name}");
            assert_eq!(outcome(d, NAMES + 1, name), Err(SplitError::TooManyNames { line: 1 }), "{d:?}: {} times {name}", NAMES + 1);
        }
    }
}
