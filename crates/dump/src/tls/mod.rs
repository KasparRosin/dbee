//! TLS for the export tools (arch §5.2): what each tool is told, decided by one pure table
//! ([`tls_plan`]). Postgres's libpq does TLS itself, end to end; MySQL's and MariaDB's tools go
//! through dbee's bridge (card M4.71), which this table only names.

mod plan;

pub use plan::{BridgeTls, LibpqTls, Root, TlsInput, TlsRefusal, ToolSide, ToolTls, Via, tls_plan};
