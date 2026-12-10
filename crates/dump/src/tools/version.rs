//! A tool's version line (`--version`'s first line, in each family's known forms), read as hostile
//! text: any line gives a [`Reported`] or `None`, never a panic.
//!
//! The forms:
//! - `pg_dump (PostgreSQL) 18.7 (Ubuntu 18.7-1.pgdg26.04+5)`, `pg_dump (PostgreSQL) 19devel`;
//! - `mysqldump  Ver 26.10.0 for Linux on x86_64 (MySQL Community Server - GPL)` (MySQL 8.0 on);
//! - `mysqldump  Ver 10.13 Distrib 5.7.44, for Linux (x86_64)` (MySQL 5.7: the client's own
//!   version, then the server's after `Distrib`);
//! - `mysqldump  Ver 10.19 Distrib 10.11.19-MariaDB, for debian-linux-gnu (x86_64)` (MariaDB
//!   before 11, under either name);
//! - `mariadb-dump from 13.0.2-MariaDB, client 10.20 for debian-linux-gnu (x86_64)` (MariaDB 11 on).

use super::ToolFamily;

/// A version as major, minor and patch; Postgres's two-part versions have patch 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Version {
    /// The leading `major[.minor[.patch]]` of `text` (`18.7`, `13.0.2-MariaDB`, `19devel`), each
    /// part at most [`PART_DIGITS`] digits; `None` without a major.
    pub fn parse(text: &str) -> Option<Version> {
        let mut parts = [0u32; 3];
        let mut rest = text;
        for (i, part) in parts.iter_mut().enumerate() {
            if i > 0 {
                match rest.strip_prefix('.') {
                    Some(r) if r.starts_with(|c: char| c.is_ascii_digit()) => rest = r,
                    _ => break,
                }
            }
            let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            if digits == 0 || digits > PART_DIGITS {
                return None;
            }
            *part = rest.get(..digits)?.parse().ok()?;
            rest = rest.get(digits..)?;
        }
        let [major, minor, patch] = parts;
        Some(Version { major, minor, patch })
    }
}

/// The most digits a version part may have: no tool has a part near a million.
const PART_DIGITS: usize = 6;

/// The most characters of [`Reported::text`].
const TEXT_MAX: usize = 32;

/// What a tool says it is: its family, its version, and the version as it wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reported {
    pub family: ToolFamily,
    pub version: Version,
    /// The version as the line wrote it (`18.7`, `26.10.0`, `19devel`), MariaDB's `-MariaDB`
    /// suffix left out.
    pub text: String,
}

/// Reads a tool's first `--version` line; `None` when it is none of the forms above.
pub fn parse_version_line(line: &str) -> Option<Reported> {
    let words: Vec<&str> = line.split_whitespace().take(16).collect();
    let after = |word: &str| words.iter().position(|w| *w == word).and_then(|i| words.get(i + 1)).copied();
    if let Some(token) = after("(PostgreSQL)") {
        return reported(ToolFamily::Postgres, token);
    }
    if let Some(token) = after("from") {
        let token = token.strip_suffix(',').unwrap_or(token);
        return token.strip_suffix("-MariaDB").and_then(|t| reported(ToolFamily::Mariadb, t));
    }
    let ver = after("Ver")?;
    // MySQL 5.7 and MariaDB before 11: the version that counts follows `Distrib`.
    let token = if ver == "Distrib" {
        None
    } else if words.contains(&"Distrib") {
        after("Distrib")
    } else {
        Some(ver)
    }?;
    let token = token.strip_suffix(',').unwrap_or(token);
    match token.split_once("-MariaDB") {
        Some((version, _)) => reported(ToolFamily::Mariadb, version),
        None => reported(ToolFamily::Mysql, token),
    }
}

fn reported(family: ToolFamily, token: &str) -> Option<Reported> {
    let version = Version::parse(token)?;
    let text = token.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '.').take(TEXT_MAX).collect();
    Some(Reported { family, version, text })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Any text is a version or none, never a panic; a version's text stays within its cap.
        #[test]
        fn any_line_parses_or_not_without_a_panic(line in "\\PC{0,300}", words in prop::collection::vec("(\\(PostgreSQL\\)|Ver|Distrib|from|-MariaDB,|[0-9]{1,9}(\\.[0-9]{0,9}){0,4}[a-z,-]{0,3})", 0..8)) {
            for text in [line, words.join(" ")] {
                if let Some(r) = parse_version_line(&text) {
                    prop_assert!(r.text.chars().count() <= TEXT_MAX);
                    prop_assert!(r.text.starts_with(|c: char| c.is_ascii_digit()));
                }
            }
        }
    }
}
