//! TLS for the export tools: what each tool is told, decided by one pure table
//! ([`tls_plan`]). Each tool does TLS itself, end to end: Postgres's through libpq's parameters,
//! MySQL's and MariaDB's through their own options.

mod plan;

pub use plan::{LibpqTls, MyTls, Root, TlsInput, TlsNote, TlsRefusal, ToolTls, Via, pins, tls_plan};
