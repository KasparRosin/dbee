//! dbee's export and import with its own code (layer L4): handed an open connection,
//! it streams rows from it into a file in one of `dbee_core::formats`.
//!
//! [`export`]: a statement's rows, as `Connection::stream` sends them, written as they arrive
//! (CSV so far), counted into the transfer's `Progress`.
//!
//! [`import`]: a CSV, JSON or JSON Lines file read for an import, matched with a table, and
//! previewed on the server in a temporary table.
//!
//! [`sqlite_db`]: a SQLite database as SQL in the shape of the `sqlite3` shell's `.dump`, with no tool.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod export;
pub mod import;
pub mod sqlite_db;
