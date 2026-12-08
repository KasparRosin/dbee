//! dbee whole-database export and import with each engine's own tools (layer L4).
//!
//! [`tools`] finds the installed `pg_dump`/`pg_restore`, `mysqldump` and `mariadb-dump`, reads
//! which family and version each is, and picks the one a server or a Postgres archive needs.
//! [`tls`] decides what a tool is told about TLS, [`secrets`] keeps the password in a private
//! per-run folder, [`command`] builds the tool's arguments and environment, and [`run`] starts it
//! on pipes, keeps its last output lines and stops it. [`export`] holds a database export's own
//! arguments, progress lines and cancel. [`exec`] runs a dump file's statements through dbee's own
//! driver connection. [`pick`] builds the `--use-list` of tables picked from an archive.
//! [`restrict`] writes a plain PostgreSQL dump on `psql`'s input behind a `\restrict` of dbee's.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod command;
pub mod exec;
pub mod exec_mysql;
pub mod export;
pub mod inspect;
pub mod pick;
pub mod restrict;
pub mod run;
pub mod secrets;
pub mod tls;
pub mod tools;
