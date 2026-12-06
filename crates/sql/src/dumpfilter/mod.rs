//! The dump filters: each statement of a dump file, as the splitter
//! ([`crate::splitter`]) hands it out, checked against its tool's allowlist before it runs. Every
//! statement gets a [`Verdict`]; anything not on the list is refused, and nothing is committed.
//!
//! The filters decide what may run; they are not what keeps two statements from running as one.
//! Each statement goes to the server as one protocol message that the server itself refuses to
//! read as two, so a text the filter and the server would split differently is an error, never
//! a statement that was not checked.

pub mod mysql;
pub mod postgres;
pub mod sqlite;
pub mod trailer;

/// What the import does with one statement or client command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Runs as written.
    Pass,
    /// Skipped: framing (`BEGIN;`, `COMMIT;`) or a client command that means nothing without
    /// the client (`\restrict`).
    Drop { why: &'static str },
    /// Runs as this text instead (`CREATE SCHEMA IF NOT EXISTS`, an event loaded disabled, a
    /// `DEFINER` removed).
    Rewrite { text: Vec<u8>, why: &'static str },
    /// Ends the import before anything is committed (`dumpRefused`), saying why.
    Refuse { why: String },
}
