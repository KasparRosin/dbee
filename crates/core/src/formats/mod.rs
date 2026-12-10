//! The file formats dbee writes, in one place: an export to a file and a copy to the
//! clipboard go through the same writers, each written against a [`Sink`].
//!
//! - [`csv`]: CSV with a comma, semicolon or tab, a header row on or off; NULL a bare empty field
//!   and an empty string `""`, so the two stay apart.
//!
//! An import reads a file through the readers: [`csv::CsvReader`], [`json::JsonReader`] and
//! [`jsonl::JsonLinesReader`], each a record at a time, held to [`read::ReadLimits`]; [`sniff`]
//! guesses how a file reads, [`convert`] turns its values into what a column takes, and [`infer`]
//! says what kind of values a column holds. A file in another encoding than UTF-8 is decoded to
//! it first ([`encoding`]).

pub mod convert;
pub mod csv;
pub mod encoding;
pub mod infer;
pub mod json;
pub mod jsonl;
pub mod read;
pub mod sink;
pub mod sniff;

pub use sink::Sink;
