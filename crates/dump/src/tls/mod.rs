//! TLS for the export tools: what each tool is told, decided by one pure table
//! ([`tls_plan`]). Postgres's libpq does TLS itself, end to end; MySQL's and MariaDB's tools go
//! through dbee's [`bridge`], which this table only names.

pub mod bridge;
mod plan;

pub use bridge::{Bridge, BridgeError, Upstream};

pub use plan::{BridgeTls, LibpqTls, Root, TlsInput, TlsRefusal, ToolSide, ToolTls, Via, tls_plan};
