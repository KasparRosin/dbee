//! The file formats dbee writes, in one place (arch §1.2): an export to a file and a copy to the
//! clipboard go through the same writers, each written against a [`Sink`].
//!
//! - [`csv`]: CSV with a comma, semicolon or tab, a header row on or off; NULL a bare empty field
//!   and an empty string `""`, so the two stay apart.

pub mod csv;
pub mod json;
pub mod jsonl;
pub mod sink;

pub use sink::Sink;
