//! dbee whole-database export and import with each engine's own tools (layer L4, arch §5).
//!
//! [`tools`] finds the installed `pg_dump`/`pg_restore`, `mysqldump` and `mariadb-dump`, reads
//! which family and version each is, and picks the one a server or a Postgres archive needs.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod tools;
