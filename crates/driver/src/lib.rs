//! dbee driver interface (layer L3): what every database driver provides, so the engine holds
//! connections without naming a driver.
//!
//! - [`Driver`] opens a [`Connection`] for the database types it serves; [`Cancel`] stops what
//!   runs on one. [`Drivers`] finds the driver for a type.
//! - [`DbError`] is every driver's error, with [`Meaning`]s for the server errors dbee acts on.
//! - Shared by the drivers: the all-or-nothing apply ([`apply::apply`], over an engine's
//!   [`ApplySession`]) and its [`ApplyGate`], the TLS setup ([`tls`]), the catalog building
//!   ([`catalog`]), a table's indexes and triggers ([`structure`]) and the checks of a file driver's file ([`files`]).
//!
//! Values are text exactly as the server prints them. Drivers log hosts, ports and error codes
//! only: never SQL text, passwords, server messages or cell values.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod api;
pub mod apply;
pub mod catalog;
pub mod error;
pub mod files;
pub mod held;
pub mod registry;
pub mod structure;
pub mod tls;
pub mod transfer;

pub use api::{
    BoxFuture, CATALOG_LIMITS, CONNECT_TIMEOUT, Cancel, Connection, Dangling, DbFuture, Driver, FileRan, Limits, PAGE_LIMITS, Purpose, QUERY_LIMITS,
    ROW_COST, SchemaEntry, ServerInfo, Stopped, Target, TlsState, TransactionState, cancel_not_delivered, cell_cost, column_cost, connect_first,
    result_cost, tune, within,
};
pub use apply::{ApplyError, ApplyGate, ApplySession};
pub use catalog::{CatalogBudget, CatalogBuilder};
pub use error::{DbError, MAX_MESSAGE, MAX_VERSION, Meaning, ServerError, kept_bytes, kept_text, size_text};
pub use files::{PartError, PartFile, allowed_file, plain_file};
pub use held::{HeldLiterals, Stored};
pub use registry::Drivers;
